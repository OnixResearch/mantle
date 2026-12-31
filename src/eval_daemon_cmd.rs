//! Portable loopback persistent incremental Nickel 1.18 evaluation daemon.
//!
//! Exposes `mantle eval-daemon serve`, `mantle eval-daemon query`, and
//! `mantle eval-daemon ping` over portable loopback TCP (`127.0.0.1` / `[::1]`)
//! with zero Unix-only APIs.
//! Warm sessions track transitive Nickel import dependencies via
//! [`crunch_eval::watch_imports`] and retain AST-proven independent roots in
//! [`crunch_eval::session::incremental::PersistentRootCache`], serving
//! unchanged queries from memory in sub-millisecond latency while failing
//! closed on any edit, deletion, syntax error, or protocol violation.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Read as _;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::UNIX_EPOCH;

use clap::Args;
use clap::Subcommand;
use clap::ValueEnum;
use crunch_eval::session::incremental::PersistentRootCache;
use mantle_dice::DepGraphCacheConfig;
use mantle_dice::DepGraphLookup;
use mantle_dice::PersistentDepGraphCache;
use mantle_dice::SharedFileDigestCache;
use serde::Deserialize;
use serde::Serialize;
use tokio::io::AsyncBufRead;
use tokio::io::AsyncBufReadExt as _;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt as _;
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::task::JoinSet;

use crate::errors::RunError;

/// Schema identifier for daemon startup readiness notifications.
pub const EVAL_DAEMON_READY_SCHEMA: &str = "mantle.eval-daemon.ready.v1";
/// Schema identifier for daemon shutdown telemetry summaries.
pub const EVAL_DAEMON_SUMMARY_SCHEMA: &str = "mantle.eval-daemon.summary.v1";
/// Schema identifier for newline-delimited JSON evaluation requests.
pub const EVAL_DAEMON_REQUEST_SCHEMA: &str = "mantle.eval-daemon.request.v1";
/// Schema identifier for newline-delimited JSON evaluation responses.
pub const EVAL_DAEMON_RESPONSE_SCHEMA: &str = "mantle.eval-daemon.response.v1";
/// Schema identifier for newline-delimited JSON health/status ping responses.
pub const EVAL_DAEMON_PING_SCHEMA: &str = "mantle.eval-daemon.ping.v1";

/// Default maximum warm incremental evaluation sessions held in memory.
pub const DEFAULT_MAX_SESSIONS: usize = 256;
/// Minimum allowed `--max-sessions` bound.
pub const MIN_MAX_SESSIONS: usize = 1;
/// Maximum allowed `--max-sessions` bound.
pub const MAX_MAX_SESSIONS: usize = 1_024;
/// Maximum allowed `--prewarm` entries on daemon startup.
pub const MAX_PREWARM_FILES: usize = 32;
/// Strict upper bound on any single newline-delimited JSON wire frame (16 MiB).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

const BASIS_POINTS_MAX: u64 = 10_000;
const MAX_ATTR_SEGMENTS: usize = 64;
const MAX_ATTR_LEN_BYTES: usize = 1_024;
const MAX_IMPORT_PATHS_PER_QUERY: usize = 64;
const MAX_TRACKED_FILE_BYTES: u64 = 16_777_216;
const MAX_TRACKED_TOTAL_BYTES: u64 = 134_217_728;
const MAX_PARALLEL_BATCH_WORKERS: usize = 16;
const DAEMON_IO_TIMEOUT_SECS: u64 = 60;
const MAX_RECORDED_WARM_LATENCIES: usize = 4_096;
const MAX_CONCURRENT_CONNECTIONS: usize = 64;

/// Top-level arguments for `mantle eval-daemon`.
#[derive(Args, Debug, Clone)]
pub struct EvalDaemonArgs {
    #[command(subcommand)]
    pub action: EvalDaemonAction,
}

/// Subcommands under `mantle eval-daemon`.
#[derive(Subcommand, Debug, Clone)]
pub enum EvalDaemonAction {
    /// Run a persistent loopback incremental Nickel 1.18 evaluation daemon.
    Serve(EvalDaemonServeArgs),
    /// Query a running persistent incremental Nickel 1.18 evaluation daemon.
    Query(EvalDaemonQueryArgs),
    /// Probe a running eval daemon for liveness and live cache telemetry without evaluating.
    Ping {
        /// Loopback TCP address (`<host:port>`) of the running eval daemon.
        #[arg(long)]
        server: SocketAddr,
    },
}

/// Arguments for `mantle eval-daemon serve`.
#[derive(Args, Debug, Clone)]
pub struct EvalDaemonServeArgs {
    /// TCP bind address (`<host:port>`). Refuses non-loopback addresses unless
    /// `--allow-non-loopback` is explicitly passed.
    #[arg(long, default_value = "127.0.0.1:0")]
    pub listen: SocketAddr,

    /// Permit binding to a non-loopback address (disabled by default for safety).
    #[arg(long = "allow-non-loopback")]
    pub allow_non_loopback: bool,

    /// Exit cleanly after serving this many requests (optional; deterministic bound for tests).
    #[arg(long = "max-requests")]
    pub max_requests: Option<u64>,

    /// Maximum warm incremental evaluation sessions retained in memory (1..=1024, LRU eviction).
    #[arg(long = "max-sessions", default_value_t = DEFAULT_MAX_SESSIONS)]
    pub max_sessions: usize,

    /// Additional default import paths for Nickel evaluation.
    #[arg(long = "import-path", short = 'I')]
    pub import_paths: Vec<PathBuf>,

    /// Pre-evaluate one or more Nickel files on startup before accepting queries (max 32).
    #[arg(long = "prewarm")]
    pub prewarm: Vec<PathBuf>,

    /// Optional dotted attribute path applied to `--prewarm` entries (e.g. `foo` or `foo.bar`).
    #[arg(long = "prewarm-attr")]
    pub prewarm_attr: Option<String>,

    /// Optional persistent L2 disk-backed BLAKE3 dependency-graph cache directory.
    /// When set, restarted daemons hit verified cached evaluations in milliseconds.
    #[arg(long = "cache-dir")]
    pub cache_dir: Option<PathBuf>,
}

/// Output format for `mantle eval-daemon query`.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EvalDaemonQueryFormat {
    /// Print canonical evaluated JSON matching `mantle eval` (or full envelope with global
    /// `--json`).
    #[default]
    Json,
    /// Always print the full structured `mantle.eval-daemon.response.v1` JSON envelope.
    Envelope,
}

/// Arguments for `mantle eval-daemon query`.
#[derive(Args, Debug, Clone)]
pub struct EvalDaemonQueryArgs {
    /// Loopback TCP address (`<host:port>`) of the running eval daemon.
    #[arg(long)]
    pub server: SocketAddr,

    /// Path to the Nickel entry file to evaluate.
    pub file: PathBuf,

    /// Optional dotted attribute path to project lazily (e.g. `foo` or `foo.bar`).
    #[arg(long)]
    pub attr: Option<String>,

    /// Output format (`json` or `envelope`).
    #[arg(long, value_enum, default_value_t = EvalDaemonQueryFormat::Json)]
    pub format: EvalDaemonQueryFormat,

    /// Additional import paths for Nickel evaluation.
    #[arg(long = "import-path", short = 'I')]
    pub import_paths: Vec<PathBuf>,
}

/// Structured startup readiness line emitted by `mantle eval-daemon serve`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalDaemonReady {
    pub schema: String,
    pub listen: String,
    pub max_sessions: usize,
    pub max_requests: Option<u64>,
    #[serde(default)]
    pub prewarmed_sessions: u64,
    #[serde(default)]
    pub prewarm_duration_us: u64,
}

/// Structured shutdown summary emitted by `mantle eval-daemon serve`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalDaemonSummary {
    pub schema: String,
    pub listen: String,
    #[serde(default)]
    pub uptime_ms: u64,
    pub total_queries: u64,
    pub warm_hits: u64,
    pub cold_evals: u64,
    pub incremental_re_evals: u64,
    pub failed_queries: u64,
    pub sessions_evicted: u64,
    pub active_sessions: usize,
    pub warm_hit_total_us: u64,
    pub median_warm_hit_us: Option<u64>,
    #[serde(default)]
    pub prewarmed_sessions: u64,
    #[serde(default)]
    pub prewarm_duration_us: u64,
    #[serde(default)]
    pub warm_hit_rate_bps: u64,
    #[serde(default)]
    pub disk_cache_hits: u64,
    #[serde(default)]
    pub corrupt_disk_entries: u64,
}

/// Operation selector carried on newline-delimited wire requests.
///
/// Missing `"op"` defaults to [`EvalDaemonOp::Eval`] for 100% backwards compatibility
/// with existing `mantle.eval-daemon.request.v1` query frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EvalDaemonOp {
    #[default]
    Eval,
    Ping,
}

fn default_request_schema() -> String {
    EVAL_DAEMON_REQUEST_SCHEMA.to_string()
}

/// Wire ping request framed as a single newline-delimited JSON line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalDaemonPingRequest {
    #[serde(default = "default_request_schema")]
    pub schema: String,
    pub op: EvalDaemonOp,
}

/// Wire health/status ping response framed as a single newline-delimited JSON line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalDaemonPingResponse {
    pub schema: String,
    pub ok: bool,
    pub listen: String,
    pub uptime_ms: u64,
    pub total_queries: u64,
    pub warm_hits: u64,
    pub cold_evals: u64,
    pub incremental_re_evals: u64,
    pub failed_queries: u64,
    pub active_sessions: usize,
    pub max_sessions: usize,
    pub sessions_evicted: u64,
    pub median_warm_hit_us: Option<u64>,
    #[serde(default)]
    pub prewarmed_sessions: u64,
    #[serde(default)]
    pub prewarm_duration_us: u64,
    #[serde(default)]
    pub warm_hit_rate_bps: u64,
    #[serde(default)]
    pub disk_cache_hits: u64,
    #[serde(default)]
    pub corrupt_disk_entries: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireEvalRequest {
    schema: String,
    #[serde(default)]
    op: EvalDaemonOp,
    entry: PathBuf,
    #[serde(default)]
    attr: Option<String>,
    #[serde(default)]
    import_paths: Vec<PathBuf>,
}

enum ParsedWireRequest {
    Eval(EvalDaemonRequest),
    Ping { schema: String },
}

/// Wire request framed as a single newline-delimited JSON line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalDaemonRequest {
    pub schema: String,
    pub entry: PathBuf,
    #[serde(default)]
    pub attr: Option<String>,
    #[serde(default)]
    pub import_paths: Vec<PathBuf>,
}

/// Wire response framed as a single newline-delimited JSON line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalDaemonResponse {
    pub schema: String,
    pub ok: bool,
    pub cache_hit: bool,
    pub re_evaluated: bool,
    pub output_json: Option<String>,
    pub output_blake3: Option<String>,
    pub eval_us: u64,
    pub eval_ms: u64,
    pub tracked_files: usize,
    pub invalidated_files: Vec<String>,
    pub reused_roots: Vec<String>,
    pub executed_roots: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SessionKey {
    canonical_entry: PathBuf,
    canonical_import_paths: Vec<PathBuf>,
    attr: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileFingerprint {
    len_bytes: u64,
    mtime_unix_nanos: Option<u128>,
    blake3: [u8; 32],
}

#[derive(Clone, Debug)]
struct CachedEvalSnapshot {
    output_json: String,
    output_blake3: String,
    stdlib_fingerprint: String,
    fingerprints: BTreeMap<PathBuf, FileFingerprint>,
    last_roots: Vec<String>,
}

#[derive(Default)]
struct SessionSlot {
    has_completed_eval: bool,
    root_cache: PersistentRootCache<serde_json::Value>,
    cached: Option<CachedEvalSnapshot>,
}

struct SessionTableEntry {
    last_used_seq: u64,
    slot: Arc<Mutex<SessionSlot>>,
}

#[derive(Default)]
struct SessionTable {
    slots: BTreeMap<SessionKey, SessionTableEntry>,
    access_seq: u64,
}

impl SessionTable {
    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.saturating_add(1);
        self.access_seq
    }
}

#[derive(Default)]
struct DaemonMetrics {
    total_queries: AtomicU64,
    warm_hits: AtomicU64,
    disk_cache_hits: AtomicU64,
    corrupt_disk_entries: AtomicU64,
    cold_evals: AtomicU64,
    incremental_re_evals: AtomicU64,
    failed_queries: AtomicU64,
    sessions_evicted: AtomicU64,
    prewarmed_sessions: AtomicU64,
    prewarm_duration_us: AtomicU64,
    warm_hit_total_us: AtomicU64,
    warm_hit_samples_us: Mutex<Vec<u64>>,
}

struct FreshEvalOutput {
    output_json: String,
    reused_roots: Vec<String>,
    executed_roots: Vec<String>,
}

#[derive(Debug)]
enum FrameReadError {
    Oversized { limit_bytes: usize },
    Malformed(String),
    Io(std::io::Error),
}

/// Return the operator command label for `mantle eval-daemon`.
pub(crate) fn command_label(args: &EvalDaemonArgs) -> &'static str {
    match &args.action {
        EvalDaemonAction::Serve(_) => "eval-daemon.serve",
        EvalDaemonAction::Query(_) => "eval-daemon.query",
        EvalDaemonAction::Ping { .. } => "eval-daemon.ping",
    }
}

/// Dispatch `mantle eval-daemon` on a dedicated Tokio runtime.
pub(crate) fn run(args: &EvalDaemonArgs, is_json_output: bool) -> Result<(), RunError> {
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| RunError::Internal(format!("eval-daemon tokio runtime: {error}")))?;
    match &args.action {
        EvalDaemonAction::Serve(serve_args) => {
            runtime.block_on(run_serve(serve_args, is_json_output))?;
            Ok(())
        }
        EvalDaemonAction::Query(query_args) => runtime.block_on(run_query(query_args, is_json_output)),
        EvalDaemonAction::Ping { server } => runtime.block_on(run_ping(*server, is_json_output)),
    }
}

/// Validate serve arguments fail-closed before binding a socket.
pub fn validate_serve_args(args: &EvalDaemonServeArgs) -> Result<(), RunError> {
    if !args.allow_non_loopback && !args.listen.ip().is_loopback() {
        return Err(RunError::Internal(format!(
            "eval-daemon serve refuses non-loopback listen address {}; pass --allow-non-loopback to override",
            args.listen
        )));
    }
    if !(MIN_MAX_SESSIONS..=MAX_MAX_SESSIONS).contains(&args.max_sessions) {
        return Err(RunError::Internal(format!(
            "--max-sessions must be within {MIN_MAX_SESSIONS}..={MAX_MAX_SESSIONS}, got {}",
            args.max_sessions
        )));
    }
    if args.max_requests == Some(0) {
        return Err(RunError::Internal("--max-requests must be at least 1".to_string()));
    }
    if args.import_paths.len() > MAX_IMPORT_PATHS_PER_QUERY {
        return Err(RunError::Internal(format!(
            "too many --import-path entries ({} > {MAX_IMPORT_PATHS_PER_QUERY})",
            args.import_paths.len()
        )));
    }
    if args.prewarm.len() > MAX_PREWARM_FILES {
        return Err(RunError::Internal(format!(
            "too many --prewarm entries ({} > {MAX_PREWARM_FILES})",
            args.prewarm.len()
        )));
    }
    if args.prewarm.len() > args.max_sessions {
        return Err(RunError::Internal(format!(
            "--prewarm entry count ({}) exceeds --max-sessions ({})",
            args.prewarm.len(),
            args.max_sessions
        )));
    }
    if let Some(attr) = &args.prewarm_attr {
        parse_attr_segments(attr)
            .map_err(|message| RunError::Internal(format!("invalid --prewarm-attr '{attr}': {message}")))?;
    }
    if let Some(cache_dir) = &args.cache_dir {
        if cache_dir.as_os_str().is_empty() {
            return Err(RunError::Internal("--cache-dir must not be empty".to_string()));
        }
        if let Ok(meta) = std::fs::symlink_metadata(cache_dir) {
            if meta.file_type().is_symlink() {
                return Err(RunError::Internal(format!("--cache-dir '{}' must not be a symlink", cache_dir.display())));
            }
            if !meta.file_type().is_dir() {
                return Err(RunError::Internal(format!("--cache-dir '{}' is not a directory", cache_dir.display())));
            }
        }
    }
    Ok(())
}

/// Bind a validated TCP listener for `mantle eval-daemon serve`.
pub async fn bind_eval_daemon_listener(args: &EvalDaemonServeArgs) -> Result<TcpListener, RunError> {
    validate_serve_args(args)?;
    TcpListener::bind(args.listen)
        .await
        .map_err(|error| RunError::Internal(format!("binding eval-daemon listener on {}: {error}", args.listen)))
}

/// Build and prewarm an [`EvalDaemonEngine`] before emitting readiness or accepting connections.
pub async fn prepare_eval_daemon_engine(args: &EvalDaemonServeArgs) -> Result<EvalDaemonEngine, RunError> {
    validate_serve_args(args)?;
    let max_sessions = args.max_sessions;
    let import_paths = args.import_paths.clone();
    let prewarm = args.prewarm.clone();
    let prewarm_attr = args.prewarm_attr.clone();
    let cache_dir = args.cache_dir.clone();
    tokio::task::spawn_blocking(move || {
        let mut engine = EvalDaemonEngine::new_with_cache_dir(max_sessions, import_paths, cache_dir)?;
        engine.prewarm_entries(&prewarm, prewarm_attr.as_deref())?;
        Ok(engine)
    })
    .await
    .map_err(|error| RunError::Internal(format!("eval-daemon prewarm worker failed: {error}")))?
}

async fn run_serve(args: &EvalDaemonServeArgs, is_json_output: bool) -> Result<EvalDaemonSummary, RunError> {
    let engine = prepare_eval_daemon_engine(args).await?;
    let listener = bind_eval_daemon_listener(args).await?;
    let local_addr = listener
        .local_addr()
        .map_err(|error| RunError::Internal(format!("querying eval-daemon listen addr: {error}")))?;
    let ready = engine.ready_notice(local_addr, args.max_requests);
    emit_ready_notice(&ready, is_json_output)?;
    let summary = serve_on_listener_with_engine(listener, args.clone(), engine, None).await?;
    emit_summary_notice(&summary, is_json_output)?;
    Ok(summary)
}

fn emit_ready_notice(ready: &EvalDaemonReady, is_json_output: bool) -> Result<(), RunError> {
    let mut stdout = std::io::stdout().lock();
    if is_json_output {
        let encoded = serde_json::to_string(ready)
            .map_err(|error| RunError::Internal(format!("serializing ready notice: {error}")))?;
        writeln!(stdout, "{encoded}").map_err(|error| RunError::Internal(format!("writing ready notice: {error}")))?;
    } else {
        writeln!(
            stdout,
            "eval-daemon ready listen={} max_sessions={} prewarmed_sessions={} prewarm_duration_us={}",
            ready.listen, ready.max_sessions, ready.prewarmed_sessions, ready.prewarm_duration_us,
        )
        .map_err(|error| RunError::Internal(format!("writing ready notice: {error}")))?;
    }
    stdout.flush().map_err(|error| RunError::Internal(format!("flushing ready notice: {error}")))?;
    Ok(())
}

fn emit_summary_notice(summary: &EvalDaemonSummary, is_json_output: bool) -> Result<(), RunError> {
    let mut stdout = std::io::stdout().lock();
    if is_json_output {
        let encoded = serde_json::to_string(summary)
            .map_err(|error| RunError::Internal(format!("serializing daemon summary: {error}")))?;
        writeln!(stdout, "{encoded}")
            .map_err(|error| RunError::Internal(format!("writing daemon summary: {error}")))?;
    } else {
        writeln!(
            stdout,
            "eval-daemon shutdown listen={} uptime_ms={} total_queries={} warm_hits={} warm_hit_rate_bps={} cold_evals={} incremental_re_evals={} failed_queries={} sessions_evicted={} prewarmed_sessions={}",
            summary.listen,
            summary.uptime_ms,
            summary.total_queries,
            summary.warm_hits,
            summary.warm_hit_rate_bps,
            summary.cold_evals,
            summary.incremental_re_evals,
            summary.failed_queries,
            summary.sessions_evicted,
            summary.prewarmed_sessions,
        )
        .map_err(|error| RunError::Internal(format!("writing daemon summary: {error}")))?;
    }
    stdout.flush().map_err(|error| RunError::Internal(format!("flushing daemon summary: {error}")))?;
    Ok(())
}

/// Serve requests on an already-bound TCP listener until `--max-requests`,
/// `external_shutdown`, or `tokio::signal::ctrl_c()` triggers clean exit.
pub async fn serve_on_listener(
    listener: TcpListener,
    args: EvalDaemonServeArgs,
    external_shutdown: Option<Arc<Notify>>,
) -> Result<EvalDaemonSummary, RunError> {
    let engine = prepare_eval_daemon_engine(&args).await?;
    serve_on_listener_with_engine(listener, args, engine, external_shutdown).await
}

/// Serve requests on an already-bound TCP listener using a prewarmed [`EvalDaemonEngine`].
pub async fn serve_on_listener_with_engine(
    listener: TcpListener,
    args: EvalDaemonServeArgs,
    engine: EvalDaemonEngine,
    external_shutdown: Option<Arc<Notify>>,
) -> Result<EvalDaemonSummary, RunError> {
    validate_serve_args(&args)?;
    let local_addr = listener
        .local_addr()
        .map_err(|error| RunError::Internal(format!("reading listener address: {error}")))?;
    let engine = Arc::new(engine);
    let reserved_requests = Arc::new(AtomicU64::new(0));
    let max_requests_hit = Arc::new(Notify::new());
    let conn_semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let mut tasks = JoinSet::new();
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        if let Some(limit) = args.max_requests
            && reserved_requests.load(Ordering::Acquire) >= limit
        {
            break;
        }
        let external_wait = async {
            if let Some(notify) = &external_shutdown {
                notify.notified().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            _ = max_requests_hit.notified() => break,
            _ = external_wait => break,
            signal_result = &mut ctrl_c => {
                if let Err(error) = signal_result {
                    tracing::warn!(%error, "ctrl_c signal handler error during eval-daemon serve");
                }
                break;
            }
            accept_result = listener.accept() => {
                let (stream, _peer) = match accept_result {
                    Ok(pair) => pair,
                    Err(error) => {
                        tracing::warn!(%error, "eval-daemon accept error");
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&conn_semaphore).acquire_owned().await else {
                    break;
                };
                let engine_ref = Arc::clone(&engine);
                let reserved_ref = Arc::clone(&reserved_requests);
                let notify_ref = Arc::clone(&max_requests_hit);
                let max_requests = args.max_requests;
                tasks.spawn(async move {
                    let _permit = permit;
                    handle_connection(stream, local_addr, engine_ref, reserved_ref, max_requests, notify_ref).await;
                });
            }
        }
    }

    while tasks.join_next().await.is_some() {}

    Ok(engine.summary(local_addr))
}

fn try_reserve_request_slot(counter: &AtomicU64, max_requests: Option<u64>) -> bool {
    let Some(limit) = max_requests else {
        counter.fetch_add(1, Ordering::AcqRel);
        return true;
    };
    let mut current = counter.load(Ordering::Acquire);
    while current < limit {
        match counter.compare_exchange(current, current + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
    false
}

fn parse_wire_request(frame_bytes: &[u8]) -> Result<ParsedWireRequest, String> {
    let raw: serde_json::Value =
        serde_json::from_slice(frame_bytes).map_err(|error| format!("invalid JSON request: {error}"))?;
    let Some(object) = raw.as_object() else {
        return Err("invalid JSON request: expected JSON object".to_string());
    };
    let op = match object.get("op") {
        None => EvalDaemonOp::Eval,
        Some(value) => serde_json::from_value::<EvalDaemonOp>(value.clone())
            .map_err(|_| format!("invalid JSON request: unsupported op {value}, expected \"eval\" or \"ping\""))?,
    };
    match op {
        EvalDaemonOp::Eval => {
            let wire: WireEvalRequest =
                serde_json::from_value(raw).map_err(|error| format!("invalid JSON request: {error}"))?;
            debug_assert_eq!(wire.op, EvalDaemonOp::Eval);
            Ok(ParsedWireRequest::Eval(EvalDaemonRequest {
                schema: wire.schema,
                entry: wire.entry,
                attr: wire.attr,
                import_paths: wire.import_paths,
            }))
        }
        EvalDaemonOp::Ping => {
            let wire: EvalDaemonPingRequest =
                serde_json::from_value(raw).map_err(|error| format!("invalid JSON request: {error}"))?;
            debug_assert_eq!(wire.op, EvalDaemonOp::Ping);
            Ok(ParsedWireRequest::Ping { schema: wire.schema })
        }
    }
}

/// Handle one accepted loopback TCP connection.
///
/// Valid `"op": "ping"` frames are read-only liveness/telemetry probes: they do
/// not increment `total_queries`, do not mutate session LRU ordering, and do not
/// consume `--max-requests` evaluation slots. Evaluation queries and protocol
/// violations (malformed frames, invalid JSON, unsupported ops, or wrong schemas)
/// count against both `total_queries` and `--max-requests`.
async fn handle_connection(
    stream: TcpStream,
    local_addr: SocketAddr,
    engine: Arc<EvalDaemonEngine>,
    reserved_requests: Arc<AtomicU64>,
    max_requests: Option<u64>,
    max_requests_hit: Arc<Notify>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let timeout = Duration::from_secs(DAEMON_IO_TIMEOUT_SECS);

    loop {
        let read_outcome = tokio::time::timeout(timeout, read_bounded_frame_line(&mut reader, MAX_FRAME_BYTES)).await;
        let frame_bytes = match read_outcome {
            Ok(Ok(Some(bytes))) => bytes,
            Ok(Ok(None)) => break,
            Ok(Err(frame_err)) => {
                if !try_reserve_request_slot(&reserved_requests, max_requests) {
                    max_requests_hit.notify_waiters();
                    break;
                }
                let error_message = match frame_err {
                    FrameReadError::Oversized { limit_bytes } => {
                        format!("request frame exceeds maximum allowed size ({limit_bytes} bytes)")
                    }
                    FrameReadError::Malformed(detail) => format!("malformed request frame: {detail}"),
                    FrameReadError::Io(err) => format!("reading request frame: {err}"),
                };
                engine.record_failed_frame();
                let response = EvalDaemonResponse::error_response(error_message, 0, Vec::new());
                let _ =
                    tokio::time::timeout(timeout, write_bounded_json_line(&mut write_half, &response, MAX_FRAME_BYTES))
                        .await;
                if max_requests.is_some_and(|limit| reserved_requests.load(Ordering::Acquire) >= limit) {
                    max_requests_hit.notify_waiters();
                }
                break;
            }
            Err(_) => {
                let response = EvalDaemonResponse::error_response(
                    format!("eval-daemon request read timed out after {DAEMON_IO_TIMEOUT_SECS}s"),
                    0,
                    Vec::new(),
                );
                let _ = write_bounded_json_line(&mut write_half, &response, MAX_FRAME_BYTES).await;
                break;
            }
        };

        if max_requests.is_some_and(|limit| reserved_requests.load(Ordering::Acquire) >= limit) {
            max_requests_hit.notify_waiters();
            break;
        }

        let parsed = parse_wire_request(&frame_bytes);
        if let Ok(ParsedWireRequest::Ping { schema }) = &parsed
            && schema == EVAL_DAEMON_REQUEST_SCHEMA
        {
            let ping_response = engine.ping_status(local_addr);
            let write_result = tokio::time::timeout(
                timeout,
                write_bounded_json_line(&mut write_half, &ping_response, MAX_FRAME_BYTES),
            )
            .await;

            if !matches!(write_result, Ok(Ok(()))) {
                break;
            }
            continue;
        }

        if !try_reserve_request_slot(&reserved_requests, max_requests) {
            max_requests_hit.notify_waiters();
            break;
        }

        let response = match parsed {
            Ok(ParsedWireRequest::Eval(request)) => {
                let engine_for_eval = Arc::clone(&engine);
                match tokio::task::spawn_blocking(move || engine_for_eval.evaluate_request(&request)).await {
                    Ok(resp) => resp,
                    Err(join_err) => {
                        EvalDaemonResponse::error_response(format!("eval worker failed: {join_err}"), 0, Vec::new())
                    }
                }
            }
            Ok(ParsedWireRequest::Ping { schema }) => {
                engine.record_failed_frame();
                EvalDaemonResponse::error_response(
                    format!("unsupported request schema '{schema}', expected '{EVAL_DAEMON_REQUEST_SCHEMA}'"),
                    0,
                    Vec::new(),
                )
            }
            Err(error_message) => {
                engine.record_failed_frame();
                EvalDaemonResponse::error_response(error_message, 0, Vec::new())
            }
        };

        let write_result =
            tokio::time::timeout(timeout, write_bounded_json_line(&mut write_half, &response, MAX_FRAME_BYTES)).await;

        if max_requests.is_some_and(|limit| reserved_requests.load(Ordering::Acquire) >= limit) {
            max_requests_hit.notify_waiters();
            break;
        }

        if !matches!(write_result, Ok(Ok(()))) {
            break;
        }
    }
}

async fn send_wire_request_frame<T: Serialize>(server: SocketAddr, request: &T) -> Result<Vec<u8>, RunError> {
    let timeout = Duration::from_secs(DAEMON_IO_TIMEOUT_SECS);
    let stream = tokio::time::timeout(timeout, TcpStream::connect(server))
        .await
        .map_err(|_| RunError::Internal(format!("connecting to eval-daemon {server} timed out")))?
        .map_err(|error| RunError::Internal(format!("connecting to eval-daemon {server}: {error}")))?;

    let (read_half, mut write_half) = stream.into_split();
    tokio::time::timeout(timeout, write_bounded_json_line(&mut write_half, request, MAX_FRAME_BYTES))
        .await
        .map_err(|_| RunError::Internal(format!("sending eval-daemon request to {server} timed out")))??;

    let mut reader = BufReader::new(read_half);
    tokio::time::timeout(timeout, read_bounded_frame_line(&mut reader, MAX_FRAME_BYTES))
        .await
        .map_err(|_| RunError::Internal(format!("reading eval-daemon response from {server} timed out")))?
        .map_err(|frame_err| match frame_err {
            FrameReadError::Oversized { limit_bytes } => {
                RunError::Internal(format!("eval-daemon response exceeded maximum size ({limit_bytes} bytes)"))
            }
            FrameReadError::Malformed(detail) => {
                RunError::Internal(format!("malformed eval-daemon response frame: {detail}"))
            }
            FrameReadError::Io(err) => RunError::Internal(format!("reading eval-daemon response: {err}")),
        })?
        .ok_or_else(|| RunError::Internal(format!("eval-daemon {server} closed connection without a response")))
}

/// Send one evaluation query over TCP to a running `mantle eval-daemon serve`.
pub async fn send_query_request(
    server: SocketAddr,
    request: &EvalDaemonRequest,
) -> Result<EvalDaemonResponse, RunError> {
    let frame = send_wire_request_frame(server, request).await?;
    let response: EvalDaemonResponse = serde_json::from_slice(&frame)
        .map_err(|error| RunError::Internal(format!("decoding eval-daemon response JSON: {error}")))?;
    if response.schema != EVAL_DAEMON_RESPONSE_SCHEMA {
        return Err(RunError::Internal(format!(
            "unexpected eval-daemon response schema '{}', expected '{EVAL_DAEMON_RESPONSE_SCHEMA}'",
            response.schema
        )));
    }
    Ok(response)
}

/// Send one non-evaluating health/status ping over TCP to a running `mantle eval-daemon serve`.
pub async fn send_ping_request(server: SocketAddr) -> Result<EvalDaemonPingResponse, RunError> {
    let request = EvalDaemonPingRequest {
        schema: EVAL_DAEMON_REQUEST_SCHEMA.to_string(),
        op: EvalDaemonOp::Ping,
    };
    let frame = send_wire_request_frame(server, &request).await?;
    let response: EvalDaemonPingResponse = match serde_json::from_slice(&frame) {
        Ok(parsed) => parsed,
        Err(parse_err) => {
            if let Ok(err_resp) = serde_json::from_slice::<EvalDaemonResponse>(&frame)
                && !err_resp.ok
                && let Some(message) = err_resp.error
            {
                return Err(RunError::Internal(format!("eval-daemon ping failed: {message}")));
            }
            return Err(RunError::Internal(format!("decoding eval-daemon ping response JSON: {parse_err}")));
        }
    };
    if response.schema != EVAL_DAEMON_PING_SCHEMA {
        return Err(RunError::Internal(format!(
            "unexpected eval-daemon ping schema '{}', expected '{EVAL_DAEMON_PING_SCHEMA}'",
            response.schema
        )));
    }
    if !response.ok {
        return Err(RunError::Internal(format!("eval-daemon {server} reported ok=false on ping")));
    }
    Ok(response)
}

async fn run_ping(server: SocketAddr, _is_json_output: bool) -> Result<(), RunError> {
    let response = send_ping_request(server).await?;
    let encoded = serde_json::to_string(&response)
        .map_err(|error| RunError::Internal(format!("serializing ping response: {error}")))?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{encoded}").map_err(|error| RunError::Internal(format!("writing ping response: {error}")))?;
    stdout.flush().map_err(|error| RunError::Internal(format!("flushing ping response: {error}")))?;
    Ok(())
}

async fn run_query(args: &EvalDaemonQueryArgs, is_json_output: bool) -> Result<(), RunError> {
    if let Some(attr) = &args.attr {
        parse_attr_segments(attr).map_err(RunError::Eval)?;
    }
    let entry = std::fs::canonicalize(&args.file).unwrap_or_else(|_| args.file.clone());
    let import_paths: Vec<PathBuf> = args
        .import_paths
        .iter()
        .map(|path| std::fs::canonicalize(path).unwrap_or_else(|_| path.clone()))
        .collect();
    let request = EvalDaemonRequest {
        schema: EVAL_DAEMON_REQUEST_SCHEMA.to_string(),
        entry,
        attr: args.attr.clone(),
        import_paths,
    };

    let response = send_query_request(args.server, &request).await?;
    let emit_envelope = is_json_output || args.format == EvalDaemonQueryFormat::Envelope;
    if !response.ok {
        let message = response.error.unwrap_or_else(|| "eval-daemon evaluation failed".to_string());
        return Err(RunError::Eval(message));
    }

    let mut stdout = std::io::stdout().lock();
    if emit_envelope {
        let encoded = serde_json::to_string(&response)
            .map_err(|error| RunError::Internal(format!("serializing query response: {error}")))?;
        writeln!(stdout, "{encoded}")
            .map_err(|error| RunError::Internal(format!("writing query response: {error}")))?;
    } else {
        let output_json = response
            .output_json
            .as_deref()
            .ok_or_else(|| RunError::Internal("eval-daemon succeeded without output_json".to_string()))?;
        writeln!(stdout, "{output_json}")
            .map_err(|error| RunError::Internal(format!("writing query output: {error}")))?;
    }
    stdout.flush().map_err(|error| RunError::Internal(format!("flushing query output: {error}")))?;
    Ok(())
}

async fn read_bounded_frame_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, FrameReadError> {
    assert!(max_bytes > 0, "frame size limit must be positive");
    let read_cap = u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut buf = Vec::new();
    let bytes_read = reader.take(read_cap).read_until(b'\n', &mut buf).await.map_err(FrameReadError::Io)?;
    if bytes_read == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        return Err(FrameReadError::Oversized { limit_bytes: max_bytes });
    }
    if !buf.ends_with(b"\n") {
        return Err(FrameReadError::Malformed("frame missing terminating newline".to_string()));
    }
    buf.pop();
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    if buf.is_empty() {
        return Err(FrameReadError::Malformed("empty frame".to_string()));
    }
    debug_assert!(buf.len() <= max_bytes);
    Ok(Some(buf))
}

async fn write_bounded_json_line<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
    max_bytes: usize,
) -> Result<(), RunError> {
    let mut encoded = serde_json::to_vec(value)
        .map_err(|error| RunError::Internal(format!("serializing wire JSON frame: {error}")))?;
    encoded.push(b'\n');
    if encoded.len() > max_bytes {
        return Err(RunError::Internal(format!(
            "wire JSON frame size ({} bytes) exceeds maximum allowed size ({max_bytes} bytes)",
            encoded.len()
        )));
    }
    writer
        .write_all(&encoded)
        .await
        .map_err(|error| RunError::Internal(format!("writing wire JSON frame: {error}")))?;
    writer
        .flush()
        .await
        .map_err(|error| RunError::Internal(format!("flushing wire JSON frame: {error}")))?;
    Ok(())
}

impl EvalDaemonResponse {
    fn error_response(message: String, eval_us: u64, invalidated_files: Vec<String>) -> Self {
        Self {
            schema: EVAL_DAEMON_RESPONSE_SCHEMA.to_string(),
            ok: false,
            cache_hit: false,
            re_evaluated: false,
            output_json: None,
            output_blake3: None,
            eval_us,
            eval_ms: eval_us / 1_000,
            tracked_files: 0,
            invalidated_files,
            reused_roots: Vec::new(),
            executed_roots: Vec::new(),
            error: Some(message),
        }
    }
}

/// Bounded in-memory LRU incremental Nickel evaluation engine.
///
/// Uses a microsecond-held session table lock for lookup/LRU tracking and
/// per-[`SessionKey`] locks around evaluation so queries for distinct Nickel
/// files evaluate concurrently across CPU cores while duplicate queries for the
/// same key coalesce cleanly.
pub struct EvalDaemonEngine {
    max_sessions: usize,
    default_import_paths: Vec<PathBuf>,
    table: Mutex<SessionTable>,
    disk_cache: Option<PersistentDepGraphCache>,
    started_at: Instant,
    metrics: DaemonMetrics,
}

struct ColdEvalContext<'a> {
    key: &'a SessionKey,
    search_dirs: &'a [OsString],
    attr_segments: Option<&'a [String]>,
    current_stdlib_fp: String,
    invalidated_files: Vec<String>,
    was_previously_cached: bool,
    started: Instant,
    shared_digests: Option<&'a SharedFileDigestCache>,
}

impl EvalDaemonEngine {
    /// Create a new bounded incremental evaluation engine (in-memory L1 only).
    pub fn new(max_sessions: usize, default_import_paths: Vec<PathBuf>) -> Result<Self, RunError> {
        Self::new_with_cache_dir(max_sessions, default_import_paths, None)
    }

    /// Create a new bounded incremental evaluation engine optionally backed by a
    /// persistent L2 disk-backed [`PersistentDepGraphCache`].
    pub fn new_with_cache_dir(
        max_sessions: usize,
        default_import_paths: Vec<PathBuf>,
        cache_dir: Option<PathBuf>,
    ) -> Result<Self, RunError> {
        if !(MIN_MAX_SESSIONS..=MAX_MAX_SESSIONS).contains(&max_sessions) {
            return Err(RunError::Internal(format!(
                "max_sessions must be within {MIN_MAX_SESSIONS}..={MAX_MAX_SESSIONS}, got {max_sessions}"
            )));
        }
        let disk_cache = match cache_dir {
            Some(dir) => {
                let mut cfg = DepGraphCacheConfig::default();
                cfg.max_dep_file_bytes = MAX_TRACKED_FILE_BYTES;
                cfg.max_dep_total_bytes = MAX_TRACKED_TOTAL_BYTES;
                let opened = PersistentDepGraphCache::open(dir, cfg)
                    .map_err(|err| RunError::Internal(format!("opening eval-daemon L2 disk cache: {err}")))?;
                Some(opened)
            }
            None => None,
        };
        Ok(Self {
            max_sessions,
            default_import_paths,
            table: Mutex::new(SessionTable::default()),
            disk_cache,
            started_at: Instant::now(),
            metrics: DaemonMetrics::default(),
        })
    }

    /// Return the persistent L2 dependency-graph cache if configured.
    pub fn disk_cache(&self) -> Option<&PersistentDepGraphCache> {
        self.disk_cache.as_ref()
    }

    fn record_failed_frame(&self) {
        self.metrics.total_queries.fetch_add(1, Ordering::AcqRel);
        self.metrics.failed_queries.fetch_add(1, Ordering::AcqRel);
    }

    fn record_warm_hit(&self, eval_us: u64) {
        self.metrics.warm_hits.fetch_add(1, Ordering::AcqRel);
        self.metrics.warm_hit_total_us.fetch_add(eval_us, Ordering::AcqRel);
        if let Ok(mut samples) = self.metrics.warm_hit_samples_us.lock()
            && samples.len() < MAX_RECORDED_WARM_LATENCIES
        {
            samples.push(eval_us);
        }
    }

    fn active_session_count(&self) -> usize {
        self.table.lock().map(|table| table.slots.len()).unwrap_or(0)
    }

    fn median_warm_hit_us(&self) -> Option<u64> {
        self.metrics.warm_hit_samples_us.lock().ok().and_then(|samples| compute_median_us(&samples))
    }

    /// Acquire or insert the per-session slot under the brief session table lock,
    /// updating LRU ordering and evicting the least-recently-used entry if full.
    fn acquire_or_insert_slot(&self, key: &SessionKey) -> Result<Arc<Mutex<SessionSlot>>, String> {
        let mut table = self.table.lock().map_err(|_| "eval-daemon session table lock poisoned".to_string())?;
        let next_seq = table.next_seq();
        if let Some(entry) = table.slots.get_mut(key) {
            entry.last_used_seq = next_seq;
            return Ok(Arc::clone(&entry.slot));
        }

        let evicted = evict_lru_if_full(&mut table, self.max_sessions);
        if evicted > 0 {
            self.metrics.sessions_evicted.fetch_add(evicted, Ordering::AcqRel);
        }

        let slot = Arc::new(Mutex::new(SessionSlot::default()));
        table.slots.insert(key.clone(), SessionTableEntry {
            last_used_seq: next_seq,
            slot: Arc::clone(&slot),
        });
        debug_assert!(table.slots.len() <= self.max_sessions);
        Ok(slot)
    }

    /// Remove a never-completed slot from the session table after a failed initial eval.
    ///
    /// Preserves the strict lock order `slot -> table` (`table` never locks a `slot`).
    fn remove_uncompleted_slot(&self, key: &SessionKey, slot: &Arc<Mutex<SessionSlot>>) {
        if let Ok(mut table) = self.table.lock()
            && table.slots.get(key).is_some_and(|entry| Arc::ptr_eq(&entry.slot, slot))
        {
            table.slots.remove(key);
        }
    }

    /// Pre-evaluate `--prewarm` Nickel files into warm incremental sessions before
    /// accepting client connections.
    ///
    /// Fails closed if any entry cannot be resolved, evaluated, verified as JSON,
    /// or fingerprinted stably. Prewarmed evaluations do NOT increment client
    /// `total_queries`, `warm_hits`, or `cold_evals`, so a fresh client querying a
    /// prewarmed entry receives an immediate warm hit (`warm_hit_rate_bps == 10_000`).
    pub fn prewarm_entries(&mut self, entries: &[PathBuf], prewarm_attr: Option<&str>) -> Result<(), RunError> {
        if entries.len() > MAX_PREWARM_FILES {
            return Err(RunError::Internal(format!(
                "too many --prewarm entries ({} > {MAX_PREWARM_FILES})",
                entries.len()
            )));
        }
        if entries.len() > self.max_sessions {
            return Err(RunError::Internal(format!(
                "--prewarm entry count ({}) exceeds --max-sessions ({})",
                entries.len(),
                self.max_sessions
            )));
        }
        let attr_segments = match prewarm_attr {
            Some(attr) => Some(
                parse_attr_segments(attr)
                    .map_err(|message| RunError::Internal(format!("invalid --prewarm-attr '{attr}': {message}")))?,
            ),
            None => None,
        };
        if entries.is_empty() {
            self.metrics.prewarmed_sessions.store(0, Ordering::Release);
            self.metrics.prewarm_duration_us.store(0, Ordering::Release);
            return Ok(());
        }

        let started = Instant::now();
        let combined_imports = merge_import_paths(&self.default_import_paths, &[]);
        let search_dirs = crate::build_cmd::build_import_paths(&combined_imports)?;
        let current_stdlib_fp = stdlib_fingerprint();

        // Deduplicate & canonicalize prewarm entries in deterministic input order first.
        let mut unique_jobs: Vec<(PathBuf, SessionKey)> = Vec::new();
        {
            let table = self
                .table
                .lock()
                .map_err(|_| RunError::Internal("eval-daemon session table lock poisoned".to_string()))?;
            for entry in entries {
                let canonical_entry = std::fs::canonicalize(entry)
                    .map_err(|error| RunError::Eval(format!("prewarm '{}' failed: {error}", entry.display())))?;
                let key = SessionKey {
                    canonical_entry,
                    canonical_import_paths: combined_imports.clone(),
                    attr: prewarm_attr.map(ToString::to_string),
                };
                if table.slots.contains_key(&key) || unique_jobs.iter().any(|(_, existing)| existing == &key) {
                    continue;
                }
                unique_jobs.push((entry.clone(), key));
            }
        }

        if unique_jobs.is_empty() {
            return Ok(());
        }

        struct PrewarmOutcome {
            key: SessionKey,
            root_cache: PersistentRootCache<serde_json::Value>,
            snapshot: CachedEvalSnapshot,
        }

        let shared_digests = SharedFileDigestCache::new();
        let disk_cache_ref = self.disk_cache.as_ref();
        let eval_prewarm_job = |(entry, key): &(PathBuf, SessionKey)| -> Result<PrewarmOutcome, RunError> {
            // Fast L2 persistent dep-graph hydration on daemon restart!
            if let Some(disk_cache) = disk_cache_ref {
                let target_key = build_disk_target_key(key, &current_stdlib_fp);
                if let DepGraphLookup::Hit(hit) = disk_cache.lookup_verified(&target_key, Some(&shared_digests))
                    && let Ok(output_json) = String::from_utf8(hit.payload)
                    && crate::evaluation_cmd::verify_json(&output_json).is_ok()
                    && let Ok(fingerprints) = fingerprints_from_disk_deps(&hit.deps)
                    && !has_shadowed_import(&key.canonical_entry, &fingerprints)
                {
                    let output_blake3 = blake3::hash(output_json.as_bytes()).to_hex().to_string();
                    return Ok(PrewarmOutcome {
                        key: key.clone(),
                        root_cache: PersistentRootCache::default(),
                        snapshot: CachedEvalSnapshot {
                            output_json,
                            output_blake3,
                            stdlib_fingerprint: current_stdlib_fp.clone(),
                            fingerprints,
                            last_roots: Vec::new(),
                        },
                    });
                }
            }

            let pre_fingerprints =
                capture_transitive_fingerprints_with_shared(&key.canonical_entry, &search_dirs, Some(&shared_digests))
                    .map_err(|error| {
                        RunError::Eval(format!("prewarm '{}' dependency scan failed: {error}", entry.display()))
                    })?;

            let (eval_result, updated_root_cache) = run_nickel_evaluation(
                &key.canonical_entry,
                &search_dirs,
                attr_segments.as_deref(),
                &current_stdlib_fp,
                PersistentRootCache::default(),
            );
            let fresh = eval_result
                .map_err(|error| RunError::Eval(format!("prewarm '{}' evaluation failed: {error}", entry.display())))?;
            crate::evaluation_cmd::verify_json(&fresh.output_json).map_err(|error| {
                RunError::Eval(format!("prewarm '{}' JSON verification failed: {error}", entry.display()))
            })?;

            let post_fingerprints =
                capture_transitive_fingerprints(&key.canonical_entry, &search_dirs).map_err(|error| {
                    RunError::Eval(format!("prewarm '{}' post-eval dependency scan failed: {error}", entry.display()))
                })?;
            if post_fingerprints != pre_fingerprints {
                return Err(RunError::Eval(format!(
                    "prewarm '{}' changed on disk during startup prewarm",
                    entry.display()
                )));
            }

            let output_blake3 = blake3::hash(fresh.output_json.as_bytes()).to_hex().to_string();
            let mut all_roots = fresh.reused_roots;
            all_roots.extend(fresh.executed_roots);
            all_roots.sort();
            all_roots.dedup();

            if let Some(disk_cache) = disk_cache_ref {
                let target_key = build_disk_target_key(key, &current_stdlib_fp);
                let deps = disk_deps_from_fingerprints(&post_fingerprints);
                let _ = disk_cache.store(
                    &key.canonical_entry,
                    key.attr.as_deref(),
                    &target_key,
                    deps,
                    fresh.output_json.as_bytes().to_vec(),
                );
            }

            Ok(PrewarmOutcome {
                key: key.clone(),
                root_cache: updated_root_cache,
                snapshot: CachedEvalSnapshot {
                    output_json: fresh.output_json,
                    output_blake3,
                    stdlib_fingerprint: current_stdlib_fp.clone(),
                    fingerprints: post_fingerprints,
                    last_roots: all_roots,
                },
            })
        };

        let worker_count = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .clamp(1, MAX_PARALLEL_BATCH_WORKERS)
            .min(unique_jobs.len());

        let outcomes: Vec<PrewarmOutcome> = if worker_count <= 1 {
            let mut seq = Vec::with_capacity(unique_jobs.len());
            for job in &unique_jobs {
                seq.push(eval_prewarm_job(job)?);
            }
            seq
        } else {
            let next_idx = AtomicUsize::new(0);
            let failed = AtomicBool::new(false);
            let per_worker: Vec<Vec<(usize, Result<PrewarmOutcome, RunError>)>> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(worker_count);
                for _ in 0..worker_count {
                    let next_ref = &next_idx;
                    let failed_ref = &failed;
                    let jobs_ref = &unique_jobs;
                    let eval_ref = &eval_prewarm_job;
                    handles.push(scope.spawn(move || {
                        let mut local = Vec::new();
                        loop {
                            if failed_ref.load(Ordering::Acquire) {
                                break;
                            }
                            let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                            if idx >= jobs_ref.len() {
                                break;
                            }
                            let res = eval_ref(&jobs_ref[idx]);
                            if res.is_err() {
                                failed_ref.store(true, Ordering::Release);
                            }
                            local.push((idx, res));
                        }
                        local
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| vec![(0, Err(RunError::Internal("prewarm worker panicked".into())))])
                    })
                    .collect()
            });

            let mut slots: Vec<Option<Result<PrewarmOutcome, RunError>>> =
                (0..unique_jobs.len()).map(|_| None).collect();
            for chunk in per_worker {
                for (idx, res) in chunk {
                    if let Some(slot) = slots.get_mut(idx)
                        && (slot.is_none() || res.is_err())
                    {
                        *slot = Some(res);
                    }
                }
            }
            let mut ordered = Vec::with_capacity(unique_jobs.len());
            for slot in slots {
                match slot {
                    Some(Ok(outcome)) => ordered.push(outcome),
                    Some(Err(err)) => return Err(err),
                    None => return Err(RunError::Internal("prewarm worker dropped a job".into())),
                }
            }
            ordered
        };

        let mut warmed_count = 0_u64;
        let mut table = self
            .table
            .lock()
            .map_err(|_| RunError::Internal("eval-daemon session table lock poisoned".to_string()))?;
        for outcome in outcomes {
            let evicted = evict_lru_if_full(&mut table, self.max_sessions);
            if evicted > 0 {
                self.metrics.sessions_evicted.fetch_add(evicted, Ordering::AcqRel);
            }
            let next_seq = table.next_seq();
            table.slots.insert(outcome.key, SessionTableEntry {
                last_used_seq: next_seq,
                slot: Arc::new(Mutex::new(SessionSlot {
                    has_completed_eval: true,
                    root_cache: outcome.root_cache,
                    cached: Some(outcome.snapshot),
                })),
            });
            debug_assert!(table.slots.len() <= self.max_sessions);
            warmed_count = warmed_count.saturating_add(1);
        }
        drop(table);

        self.metrics.prewarmed_sessions.fetch_add(warmed_count, Ordering::AcqRel);
        self.metrics.prewarm_duration_us.fetch_add(elapsed_us(started), Ordering::AcqRel);
        Ok(())
    }

    /// Build the startup readiness notice reflecting prewarmed sessions and duration.
    pub fn ready_notice(&self, listen: SocketAddr, max_requests: Option<u64>) -> EvalDaemonReady {
        EvalDaemonReady {
            schema: EVAL_DAEMON_READY_SCHEMA.to_string(),
            listen: listen.to_string(),
            max_sessions: self.max_sessions,
            max_requests,
            prewarmed_sessions: self.metrics.prewarmed_sessions.load(Ordering::Acquire),
            prewarm_duration_us: self.metrics.prewarm_duration_us.load(Ordering::Acquire),
        }
    }

    /// Snapshot live health and cache telemetry for `mantle eval-daemon ping` without
    /// mutating query counters, session LRU state, or waiting on active evaluations.
    pub fn ping_status(&self, listen: SocketAddr) -> EvalDaemonPingResponse {
        let uptime_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let total_queries = self.metrics.total_queries.load(Ordering::Acquire);
        let warm_hits = self.metrics.warm_hits.load(Ordering::Acquire);
        let warm_hit_rate_bps = compute_warm_hit_rate_bps(warm_hits, total_queries);
        EvalDaemonPingResponse {
            schema: EVAL_DAEMON_PING_SCHEMA.to_string(),
            ok: true,
            listen: listen.to_string(),
            uptime_ms,
            total_queries,
            warm_hits,
            cold_evals: self.metrics.cold_evals.load(Ordering::Acquire),
            incremental_re_evals: self.metrics.incremental_re_evals.load(Ordering::Acquire),
            failed_queries: self.metrics.failed_queries.load(Ordering::Acquire),
            active_sessions: self.active_session_count(),
            max_sessions: self.max_sessions,
            sessions_evicted: self.metrics.sessions_evicted.load(Ordering::Acquire),
            median_warm_hit_us: self.median_warm_hit_us(),
            prewarmed_sessions: self.metrics.prewarmed_sessions.load(Ordering::Acquire),
            prewarm_duration_us: self.metrics.prewarm_duration_us.load(Ordering::Acquire),
            warm_hit_rate_bps,
            disk_cache_hits: self.metrics.disk_cache_hits.load(Ordering::Acquire),
            corrupt_disk_entries: self.metrics.corrupt_disk_entries.load(Ordering::Acquire),
        }
    }

    /// Snapshot cumulative telemetry for daemon shutdown reporting.
    pub fn summary(&self, listen: SocketAddr) -> EvalDaemonSummary {
        let uptime_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let total_queries = self.metrics.total_queries.load(Ordering::Acquire);
        let warm_hits = self.metrics.warm_hits.load(Ordering::Acquire);
        let warm_hit_rate_bps = compute_warm_hit_rate_bps(warm_hits, total_queries);
        EvalDaemonSummary {
            schema: EVAL_DAEMON_SUMMARY_SCHEMA.to_string(),
            listen: listen.to_string(),
            uptime_ms,
            total_queries,
            warm_hits,
            cold_evals: self.metrics.cold_evals.load(Ordering::Acquire),
            incremental_re_evals: self.metrics.incremental_re_evals.load(Ordering::Acquire),
            failed_queries: self.metrics.failed_queries.load(Ordering::Acquire),
            sessions_evicted: self.metrics.sessions_evicted.load(Ordering::Acquire),
            active_sessions: self.active_session_count(),
            warm_hit_total_us: self.metrics.warm_hit_total_us.load(Ordering::Acquire),
            median_warm_hit_us: self.median_warm_hit_us(),
            prewarmed_sessions: self.metrics.prewarmed_sessions.load(Ordering::Acquire),
            prewarm_duration_us: self.metrics.prewarm_duration_us.load(Ordering::Acquire),
            warm_hit_rate_bps,
            disk_cache_hits: self.metrics.disk_cache_hits.load(Ordering::Acquire),
            corrupt_disk_entries: self.metrics.corrupt_disk_entries.load(Ordering::Acquire),
        }
    }

    /// Evaluate a batch of independent requests concurrently across a bounded worker pool
    /// sharing one [`SharedFileDigestCache`], preserving exact caller order.
    pub fn evaluate_batch_parallel(
        &self,
        requests: &[EvalDaemonRequest],
        max_workers: Option<usize>,
    ) -> Vec<EvalDaemonResponse> {
        if requests.is_empty() {
            return Vec::new();
        }
        let shared_digests = SharedFileDigestCache::new();
        let default_workers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .clamp(1, MAX_PARALLEL_BATCH_WORKERS);
        let worker_count =
            max_workers.unwrap_or(default_workers).clamp(1, MAX_PARALLEL_BATCH_WORKERS).min(requests.len());

        if worker_count <= 1 {
            return requests.iter().map(|req| self.evaluate_request_internal(req, Some(&shared_digests))).collect();
        }

        let next_idx = AtomicUsize::new(0);
        let per_worker: Vec<Vec<(usize, EvalDaemonResponse)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                let next_ref = &next_idx;
                let shared_ref = &shared_digests;
                handles.push(scope.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= requests.len() {
                            break;
                        }
                        let resp = self.evaluate_request_internal(&requests[idx], Some(shared_ref));
                        local.push((idx, resp));
                    }
                    local
                }));
            }
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        vec![(
                            0,
                            EvalDaemonResponse::error_response(
                                "parallel eval batch worker panicked".into(),
                                0,
                                Vec::new(),
                            ),
                        )]
                    })
                })
                .collect()
        });

        let mut slots: Vec<Option<EvalDaemonResponse>> = (0..requests.len()).map(|_| None).collect();
        for chunk in per_worker {
            for (idx, resp) in chunk {
                if let Some(slot) = slots.get_mut(idx) {
                    *slot = Some(resp);
                }
            }
        }
        slots
            .into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| {
                    EvalDaemonResponse::error_response("missing parallel eval batch response".into(), 0, Vec::new())
                })
            })
            .collect()
    }

    /// Evaluate a single request against warm sessions, invalidating only affected state.
    ///
    /// Distinct [`SessionKey`]s execute in parallel across CPU cores; duplicate
    /// concurrent requests for the same key serialize on that key's slot and
    /// coalesce onto the cached warm result.
    pub fn evaluate_request(&self, request: &EvalDaemonRequest) -> EvalDaemonResponse {
        self.evaluate_request_internal(request, None)
    }

    fn evaluate_request_internal(
        &self,
        request: &EvalDaemonRequest,
        shared_digests: Option<&SharedFileDigestCache>,
    ) -> EvalDaemonResponse {
        let started = Instant::now();
        self.metrics.total_queries.fetch_add(1, Ordering::AcqRel);

        if request.schema != EVAL_DAEMON_REQUEST_SCHEMA {
            self.metrics.failed_queries.fetch_add(1, Ordering::AcqRel);
            return EvalDaemonResponse::error_response(
                format!("unsupported request schema '{}', expected '{EVAL_DAEMON_REQUEST_SCHEMA}'", request.schema),
                elapsed_us(started),
                Vec::new(),
            );
        }
        if request.import_paths.len() > MAX_IMPORT_PATHS_PER_QUERY {
            self.metrics.failed_queries.fetch_add(1, Ordering::AcqRel);
            return EvalDaemonResponse::error_response(
                format!(
                    "too many import_paths in request ({} > {MAX_IMPORT_PATHS_PER_QUERY})",
                    request.import_paths.len()
                ),
                elapsed_us(started),
                Vec::new(),
            );
        }

        let attr_segments = match &request.attr {
            Some(attr) => match parse_attr_segments(attr) {
                Ok(segments) => Some(segments),
                Err(message) => {
                    self.metrics.failed_queries.fetch_add(1, Ordering::AcqRel);
                    return EvalDaemonResponse::error_response(message, elapsed_us(started), Vec::new());
                }
            },
            None => None,
        };

        let canonical_entry = match std::fs::canonicalize(&request.entry) {
            Ok(path) => path,
            Err(error) => {
                self.metrics.failed_queries.fetch_add(1, Ordering::AcqRel);
                return EvalDaemonResponse::error_response(
                    format!("resolving entry '{}': {error}", request.entry.display()),
                    elapsed_us(started),
                    Vec::new(),
                );
            }
        };

        let combined_imports = merge_import_paths(&self.default_import_paths, &request.import_paths);
        let key = SessionKey {
            canonical_entry,
            canonical_import_paths: combined_imports,
            attr: request.attr.clone(),
        };
        let current_stdlib_fp = stdlib_fingerprint();

        let slot = match self.acquire_or_insert_slot(&key) {
            Ok(slot) => slot,
            Err(message) => {
                self.metrics.failed_queries.fetch_add(1, Ordering::AcqRel);
                return EvalDaemonResponse::error_response(message, elapsed_us(started), Vec::new());
            }
        };

        let mut slot_guard = match slot.lock() {
            Ok(guard) => guard,
            Err(_) => {
                self.metrics.failed_queries.fetch_add(1, Ordering::AcqRel);
                return EvalDaemonResponse::error_response(
                    "eval-daemon session slot lock poisoned".to_string(),
                    elapsed_us(started),
                    Vec::new(),
                );
            }
        };

        let (mut invalidated_files, was_previously_cached) =
            match try_warm_hit_in_slot(&slot_guard, &key, &current_stdlib_fp, started) {
                WarmCheckOutcome::Hit(response) => {
                    drop(slot_guard);
                    self.record_warm_hit(response.eval_us);
                    return response;
                }
                WarmCheckOutcome::Invalidated {
                    invalidated_files,
                    had_previous_eval,
                } => (invalidated_files, had_previous_eval),
            };

        // L2 persistent disk-backed BLAKE3 dependency-graph lookup (hits across daemon
        // restarts and after LRU eviction in milliseconds without invoking Nickel!).
        if let Some(disk_cache) = &self.disk_cache {
            let target_key = build_disk_target_key(&key, &current_stdlib_fp);
            match disk_cache.lookup_verified(&target_key, shared_digests) {
                DepGraphLookup::Hit(hit) => {
                    if let Ok(output_json) = String::from_utf8(hit.payload)
                        && crate::evaluation_cmd::verify_json(&output_json).is_ok()
                        && let Ok(fingerprints) = fingerprints_from_disk_deps(&hit.deps)
                        && !has_shadowed_import(&key.canonical_entry, &fingerprints)
                    {
                        let output_blake3 = blake3::hash(output_json.as_bytes()).to_hex().to_string();
                        let tracked_files = fingerprints.len();
                        slot_guard.has_completed_eval = true;
                        slot_guard.cached = Some(CachedEvalSnapshot {
                            output_json: output_json.clone(),
                            output_blake3: output_blake3.clone(),
                            stdlib_fingerprint: current_stdlib_fp,
                            fingerprints,
                            last_roots: Vec::new(),
                        });
                        drop(slot_guard);
                        let eval_us = elapsed_us(started);
                        self.record_warm_hit(eval_us);
                        self.metrics.disk_cache_hits.fetch_add(1, Ordering::AcqRel);
                        return EvalDaemonResponse {
                            schema: EVAL_DAEMON_RESPONSE_SCHEMA.to_string(),
                            ok: true,
                            cache_hit: true,
                            re_evaluated: false,
                            output_json: Some(output_json),
                            output_blake3: Some(output_blake3),
                            eval_us,
                            eval_ms: eval_us / 1_000,
                            tracked_files,
                            invalidated_files: Vec::new(),
                            reused_roots: Vec::new(),
                            executed_roots: Vec::new(),
                            error: None,
                        };
                    }
                    self.metrics.corrupt_disk_entries.fetch_add(1, Ordering::AcqRel);
                }
                DepGraphLookup::Invalidated { changed_files } => {
                    if invalidated_files.is_empty() {
                        invalidated_files = changed_files.into_iter().map(|p| p.display().to_string()).collect();
                    }
                }
                DepGraphLookup::Corrupt { .. } => {
                    self.metrics.corrupt_disk_entries.fetch_add(1, Ordering::AcqRel);
                }
                DepGraphLookup::Miss => {}
            }
        }

        let search_dirs = match crate::build_cmd::build_import_paths(&key.canonical_import_paths) {
            Ok(dirs) => dirs,
            Err(error) => {
                if !slot_guard.has_completed_eval {
                    self.remove_uncompleted_slot(&key, &slot);
                }
                drop(slot_guard);
                self.metrics.failed_queries.fetch_add(1, Ordering::AcqRel);
                return EvalDaemonResponse::error_response(error.to_string(), elapsed_us(started), invalidated_files);
            }
        };

        let ctx = ColdEvalContext {
            key: &key,
            search_dirs: &search_dirs,
            attr_segments: attr_segments.as_deref(),
            current_stdlib_fp,
            invalidated_files,
            was_previously_cached,
            started,
            shared_digests,
        };
        self.evaluate_slot_cold_or_incremental(&slot, &mut slot_guard, ctx)
    }

    fn evaluate_slot_cold_or_incremental(
        &self,
        slot: &Arc<Mutex<SessionSlot>>,
        slot_guard: &mut SessionSlot,
        ctx: ColdEvalContext<'_>,
    ) -> EvalDaemonResponse {
        let pre_fingerprints =
            capture_transitive_fingerprints_with_shared(&ctx.key.canonical_entry, ctx.search_dirs, ctx.shared_digests)
                .ok();
        let existing_root_cache = std::mem::take(&mut slot_guard.root_cache);

        let (eval_result, updated_root_cache) = run_nickel_evaluation(
            &ctx.key.canonical_entry,
            ctx.search_dirs,
            ctx.attr_segments,
            &ctx.current_stdlib_fp,
            existing_root_cache,
        );

        let fresh = match eval_result {
            Ok(output) => output,
            Err(error_message) => {
                slot_guard.cached = None;
                slot_guard.root_cache = updated_root_cache;
                slot_guard.root_cache.clear();
                if !slot_guard.has_completed_eval {
                    self.remove_uncompleted_slot(ctx.key, slot);
                }
                self.metrics.failed_queries.fetch_add(1, Ordering::AcqRel);
                let mut resp =
                    EvalDaemonResponse::error_response(error_message, elapsed_us(ctx.started), ctx.invalidated_files);
                resp.re_evaluated = true;
                return resp;
            }
        };

        if let Err(verify_err) = crate::evaluation_cmd::verify_json(&fresh.output_json) {
            slot_guard.cached = None;
            slot_guard.root_cache = updated_root_cache;
            slot_guard.root_cache.clear();
            if !slot_guard.has_completed_eval {
                self.remove_uncompleted_slot(ctx.key, slot);
            }
            self.metrics.failed_queries.fetch_add(1, Ordering::AcqRel);
            let mut resp = EvalDaemonResponse::error_response(
                verify_err.to_string(),
                elapsed_us(ctx.started),
                ctx.invalidated_files,
            );
            resp.re_evaluated = true;
            return resp;
        }

        let output_blake3 = blake3::hash(fresh.output_json.as_bytes()).to_hex().to_string();

        // Admit into warm session cache and persistent L2 disk cache only if post-eval
        // fingerprints still match pre-eval (guards against mid-eval edits).
        let stable_fingerprints = pre_fingerprints.and_then(|pre| {
            let post = capture_transitive_fingerprints(&ctx.key.canonical_entry, ctx.search_dirs).ok()?;
            (post == pre).then_some(post)
        });
        let tracked_files = stable_fingerprints.as_ref().map_or(0, BTreeMap::len);

        if let (Some(disk_cache), Some(fingerprints)) = (&self.disk_cache, &stable_fingerprints) {
            let target_key = build_disk_target_key(ctx.key, &ctx.current_stdlib_fp);
            let deps = disk_deps_from_fingerprints(fingerprints);
            let _ = disk_cache.store(
                &ctx.key.canonical_entry,
                ctx.key.attr.as_deref(),
                &target_key,
                deps,
                fresh.output_json.as_bytes().to_vec(),
            );
        }

        let mut all_roots = fresh.reused_roots.clone();
        all_roots.extend(fresh.executed_roots.iter().cloned());
        all_roots.sort();
        all_roots.dedup();

        let cached_snapshot = stable_fingerprints.map(|fingerprints| CachedEvalSnapshot {
            output_json: fresh.output_json.clone(),
            output_blake3: output_blake3.clone(),
            stdlib_fingerprint: ctx.current_stdlib_fp,
            fingerprints,
            last_roots: all_roots,
        });

        slot_guard.has_completed_eval = true;
        slot_guard.root_cache = updated_root_cache;
        slot_guard.cached = cached_snapshot;

        if ctx.was_previously_cached {
            self.metrics.incremental_re_evals.fetch_add(1, Ordering::AcqRel);
        } else {
            self.metrics.cold_evals.fetch_add(1, Ordering::AcqRel);
        }

        let eval_us = elapsed_us(ctx.started);
        EvalDaemonResponse {
            schema: EVAL_DAEMON_RESPONSE_SCHEMA.to_string(),
            ok: true,
            cache_hit: false,
            re_evaluated: true,
            output_json: Some(fresh.output_json),
            output_blake3: Some(output_blake3),
            eval_us,
            eval_ms: eval_us / 1_000,
            tracked_files,
            invalidated_files: ctx.invalidated_files,
            reused_roots: fresh.reused_roots,
            executed_roots: fresh.executed_roots,
            error: None,
        }
    }
}

fn evict_lru_if_full(table: &mut SessionTable, max_sessions: usize) -> u64 {
    assert!(max_sessions >= MIN_MAX_SESSIONS, "max_sessions must be >= 1");
    let mut evicted = 0_u64;
    while table.slots.len() >= max_sessions {
        let lru_key = table.slots.iter().min_by_key(|(_, entry)| entry.last_used_seq).map(|(key, _)| key.clone());
        let Some(victim) = lru_key else {
            break;
        };
        table.slots.remove(&victim);
        evicted = evicted.saturating_add(1);
    }
    debug_assert!(table.slots.len() < max_sessions);
    evicted
}

fn try_warm_hit_in_slot(
    slot: &SessionSlot,
    key: &SessionKey,
    current_stdlib_fp: &str,
    started: Instant,
) -> WarmCheckOutcome {
    let had_previous_eval = slot.has_completed_eval;
    let Some(cached) = &slot.cached else {
        return WarmCheckOutcome::Invalidated {
            invalidated_files: Vec::new(),
            had_previous_eval,
        };
    };

    let stdlib_changed = cached.stdlib_fingerprint != current_stdlib_fp;
    let shadowed = has_shadowed_import(&key.canonical_entry, &cached.fingerprints);
    let invalidated_files = find_invalidated_files(&cached.fingerprints);
    if !stdlib_changed && !shadowed && invalidated_files.is_empty() {
        let eval_us = elapsed_us(started);
        return WarmCheckOutcome::Hit(EvalDaemonResponse {
            schema: EVAL_DAEMON_RESPONSE_SCHEMA.to_string(),
            ok: true,
            cache_hit: true,
            re_evaluated: false,
            output_json: Some(cached.output_json.clone()),
            output_blake3: Some(cached.output_blake3.clone()),
            eval_us,
            eval_ms: eval_us / 1_000,
            tracked_files: cached.fingerprints.len(),
            invalidated_files: Vec::new(),
            reused_roots: cached.last_roots.clone(),
            executed_roots: Vec::new(),
            error: None,
        });
    }

    WarmCheckOutcome::Invalidated {
        invalidated_files,
        had_previous_eval,
    }
}

enum WarmCheckOutcome {
    Hit(EvalDaemonResponse),
    Invalidated {
        invalidated_files: Vec<String>,
        had_previous_eval: bool,
    },
}

fn run_nickel_evaluation(
    canonical_entry: &Path,
    search_dirs: &[OsString],
    attr_segments: Option<&[String]>,
    stdlib_fp: &str,
    mut root_cache: PersistentRootCache<serde_json::Value>,
) -> (Result<FreshEvalOutput, String>, PersistentRootCache<serde_json::Value>) {
    if let Some(segments) = attr_segments {
        root_cache.clear();
        let outcome = crunch_eval::evaluate_attr_to_canonical_json(canonical_entry, search_dirs, segments)
            .map(|output_json| FreshEvalOutput {
                output_json,
                reused_roots: Vec::new(),
                executed_roots: Vec::new(),
            })
            .map_err(|error| error.to_string());
        return (outcome, root_cache);
    }

    // Attempt AST-proven root-level incremental reuse first for plain independent-import manifests.
    match root_cache.prepare_json(canonical_entry, search_dirs, stdlib_fp.as_bytes(), || false) {
        Ok(Some(prepared)) => {
            let mut object = serde_json::Map::new();
            for (label, value) in prepared.roots() {
                object.insert(label.to_string(), value.clone());
            }
            let encoded = match serde_json::to_string(&serde_json::Value::Object(object)) {
                Ok(json) => json,
                Err(error) => {
                    root_cache.clear();
                    return (Err(format!("serializing incremental roots: {error}")), root_cache);
                }
            };
            match root_cache.commit(prepared, stdlib_fp.as_bytes(), || false) {
                Ok(diagnostics) => {
                    return (
                        Ok(FreshEvalOutput {
                            output_json: encoded,
                            reused_roots: diagnostics.reused_roots,
                            executed_roots: diagnostics.executed_roots,
                        }),
                        root_cache,
                    );
                }
                Err(crunch_eval::Error::Boundary(_)) => {
                    // Concurrent edit or boundary condition during commit: fall back cleanly.
                    root_cache.clear();
                }
                Err(error) => {
                    root_cache.clear();
                    return (Err(error.to_string()), root_cache);
                }
            }
        }
        Ok(None) | Err(crunch_eval::Error::Boundary(_)) => {
            // Non-manifest expression or configuration budget exceeded: fall through to full eval.
            root_cache.clear();
        }
        Err(error) => {
            root_cache.clear();
            return (Err(error.to_string()), root_cache);
        }
    }

    let outcome = crunch_eval::evaluate_to_canonical_json(canonical_entry, search_dirs)
        .map(|output_json| FreshEvalOutput {
            output_json,
            reused_roots: Vec::new(),
            executed_roots: Vec::new(),
        })
        .map_err(|error| error.to_string());
    (outcome, root_cache)
}

fn parse_attr_segments(attr: &str) -> Result<Vec<String>, String> {
    if attr.is_empty() {
        return Err("--attr must not be empty".to_string());
    }
    if attr.len() > MAX_ATTR_LEN_BYTES {
        return Err(format!("--attr exceeds maximum length ({MAX_ATTR_LEN_BYTES} bytes)"));
    }
    if attr.chars().any(char::is_control) {
        return Err("--attr must not contain control characters".to_string());
    }
    let segments: Vec<String> = attr.split('.').map(ToString::to_string).collect();
    if segments.len() > MAX_ATTR_SEGMENTS {
        return Err(format!("--attr exceeds maximum depth ({MAX_ATTR_SEGMENTS} segments)"));
    }
    if segments.iter().any(String::is_empty) {
        return Err(format!("--attr '{attr}' contains an empty path segment"));
    }
    Ok(segments)
}

fn merge_import_paths(defaults: &[PathBuf], per_query: &[PathBuf]) -> Vec<PathBuf> {
    let mut merged = Vec::with_capacity(defaults.len().saturating_add(per_query.len()));
    for path in defaults.iter().chain(per_query.iter()) {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if !merged.contains(&canonical) {
            merged.push(canonical);
        }
    }
    merged
}

fn stdlib_fingerprint() -> String {
    static EMBEDDED_DIGEST: OnceLock<String> = OnceLock::new();
    let mode = if crunch_eval::stdlib::is_embedded_stdlib_forced() {
        "forced"
    } else {
        "auto"
    };
    let source_dir = crunch_eval::stdlib::source_stdlib_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "embedded".to_string());
    let embedded_digest = EMBEDDED_DIGEST.get_or_init(crunch_eval::stdlib::embedded_stdlib_blake3);
    format!("{mode}:{source_dir}:{embedded_digest}")
}

fn build_disk_target_key(key: &SessionKey, stdlib_fp: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle.eval-daemon.l2-target.v1\0");
    hasher.update(crunch_eval::EVALUATOR_ID.as_bytes());
    hasher.update(b"\0");
    hasher.update(crunch_eval::EVALUATOR_VERSION.as_bytes());
    hasher.update(b"\0");
    hasher.update(stdlib_fp.as_bytes());
    hasher.update(b"\0");
    hasher.update(key.canonical_entry.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    if let Some(attr) = &key.attr {
        hasher.update(b"attr:");
        hasher.update(attr.as_bytes());
    } else {
        hasher.update(b"full");
    }
    hasher.update(b"\0");
    for imp in &key.canonical_import_paths {
        hasher.update(imp.as_os_str().as_encoded_bytes());
        hasher.update(b"\0");
    }
    format!("evald:{}", hasher.finalize().to_hex())
}

fn disk_deps_from_fingerprints(fingerprints: &BTreeMap<PathBuf, FileFingerprint>) -> BTreeMap<PathBuf, String> {
    fingerprints
        .iter()
        .map(|(path, fp)| (path.clone(), format!("blake3:{}", blake3::Hash::from_bytes(fp.blake3).to_hex())))
        .collect()
}

fn fingerprints_from_disk_deps(deps: &BTreeMap<PathBuf, String>) -> Result<BTreeMap<PathBuf, FileFingerprint>, String> {
    let mut fingerprints = BTreeMap::new();
    for (path, tagged_hash) in deps {
        let hex = tagged_hash.strip_prefix("blake3:").ok_or_else(|| "missing blake3 prefix".to_string())?;
        let parsed = blake3::Hash::from_hex(hex.as_bytes()).map_err(|_| "invalid blake3 hex".to_string())?;
        let metadata = std::fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
        let mtime_unix_nanos = metadata
            .modified()
            .ok()
            .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos());
        fingerprints.insert(path.clone(), FileFingerprint {
            len_bytes: metadata.len(),
            mtime_unix_nanos,
            blake3: *parsed.as_bytes(),
        });
    }
    Ok(fingerprints)
}

fn capture_transitive_fingerprints(
    canonical_entry: &Path,
    search_dirs: &[OsString],
) -> Result<BTreeMap<PathBuf, FileFingerprint>, String> {
    capture_transitive_fingerprints_with_shared(canonical_entry, search_dirs, None)
}

fn capture_transitive_fingerprints_with_shared(
    canonical_entry: &Path,
    search_dirs: &[OsString],
    shared_digests: Option<&SharedFileDigestCache>,
) -> Result<BTreeMap<PathBuf, FileFingerprint>, String> {
    let discovered = crunch_eval::watch_imports::source_dependencies(canonical_entry, search_dirs)
        .map_err(|error| error.to_string())?;
    let mut remaining_bytes = MAX_TRACKED_TOTAL_BYTES;
    let mut fingerprints = BTreeMap::new();

    for path in discovered {
        if let Some(shared) = shared_digests {
            let rec = shared.digest_file(&path).map_err(|err| err.to_string())?;
            if rec.len_bytes > remaining_bytes {
                return Err(format!("tracked file {} exceeds incremental byte limit", rec.canonical_path.display()));
            }
            remaining_bytes = remaining_bytes.saturating_sub(rec.len_bytes);
            let hex = rec.blake3.strip_prefix("blake3:").ok_or_else(|| "invalid shared digest format".to_string())?;
            let parsed = blake3::Hash::from_hex(hex.as_bytes()).map_err(|_| "invalid shared digest hex".to_string())?;
            fingerprints.insert(rec.canonical_path, FileFingerprint {
                len_bytes: rec.len_bytes,
                mtime_unix_nanos: Some(u128::from(rec.mtime_ns)),
                blake3: *parsed.as_bytes(),
            });
        } else {
            let canonical = std::fs::canonicalize(&path).map_err(|error| error.to_string())?;
            let fp = fingerprint_file(&canonical, remaining_bytes)?;
            remaining_bytes = remaining_bytes.saturating_sub(fp.len_bytes);
            fingerprints.insert(canonical, fp);
        }
    }
    Ok(fingerprints)
}

fn fingerprint_file(path: &Path, remaining_budget_bytes: u64) -> Result<FileFingerprint, String> {
    let limit = remaining_budget_bytes.min(MAX_TRACKED_FILE_BYTES);
    let file = std::fs::File::open(path).map_err(|error| format!("opening {}: {error}", path.display()))?;
    let metadata = file.metadata().map_err(|error| format!("stat {}: {error}", path.display()))?;
    let mtime_unix_nanos = metadata
        .modified()
        .ok()
        .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());

    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("reading {}: {error}", path.display()))?;
    let read_bytes = u64::try_from(bytes.len()).map_err(|_| "file length overflow".to_string())?;
    if read_bytes > limit {
        return Err(format!("tracked file {} exceeds incremental byte limit", path.display()));
    }
    let blake3 = *blake3::hash(&bytes).as_bytes();
    Ok(FileFingerprint {
        len_bytes: read_bytes,
        mtime_unix_nanos,
        blake3,
    })
}

fn find_invalidated_files(previous: &BTreeMap<PathBuf, FileFingerprint>) -> Vec<String> {
    let mut remaining_bytes = MAX_TRACKED_TOTAL_BYTES;
    let mut invalidated = Vec::new();
    for (path, expected) in previous {
        match fingerprint_file(path, remaining_bytes) {
            Ok(current) => {
                remaining_bytes = remaining_bytes.saturating_sub(current.len_bytes);
                if current.blake3 != expected.blake3 || current.len_bytes != expected.len_bytes {
                    invalidated.push(path.display().to_string());
                }
            }
            Err(_) => {
                invalidated.push(path.display().to_string());
            }
        }
    }
    invalidated
}

fn has_shadowed_import(canonical_entry: &Path, previous: &BTreeMap<PathBuf, FileFingerprint>) -> bool {
    let Some(entry_dir) = canonical_entry.parent() else {
        return false;
    };
    for tracked in previous.keys() {
        if tracked == canonical_entry || tracked.parent() == Some(entry_dir) {
            continue;
        }
        if let Some(file_name) = tracked.file_name() {
            let shadow_candidate = entry_dir.join(file_name);
            if shadow_candidate.exists() && !previous.contains_key(&shadow_candidate) {
                return true;
            }
        }
    }
    false
}

fn elapsed_us(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn compute_median_us(samples: &[u64]) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some(sorted[mid - 1].midpoint(sorted[mid]))
    }
}

fn compute_warm_hit_rate_bps(warm_hits: u64, total_queries: u64) -> u64 {
    if total_queries == 0 {
        return 0;
    }
    let scaled = u128::from(warm_hits).saturating_mul(u128::from(BASIS_POINTS_MAX));
    let bps = scaled / u128::from(total_queries);
    u64::try_from(bps).unwrap_or(BASIS_POINTS_MAX).min(BASIS_POINTS_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serve_args_loopback(max_sessions: usize, max_requests: Option<u64>) -> EvalDaemonServeArgs {
        EvalDaemonServeArgs {
            listen: "127.0.0.1:0".parse().expect("valid loopback addr"),
            allow_non_loopback: false,
            max_requests,
            max_sessions,
            import_paths: Vec::new(),
            prewarm: Vec::new(),
            prewarm_attr: None,
            cache_dir: None,
        }
    }

    fn make_query(entry: &Path, attr: Option<&str>) -> EvalDaemonRequest {
        EvalDaemonRequest {
            schema: EVAL_DAEMON_REQUEST_SCHEMA.to_string(),
            entry: entry.to_path_buf(),
            attr: attr.map(ToString::to_string),
            import_paths: Vec::new(),
        }
    }

    #[test]
    fn fail_closed_non_loopback_rejection_and_allow_override() {
        let public_v4 = EvalDaemonServeArgs {
            listen: "0.0.0.0:9999".parse().expect("valid SocketAddr"),
            allow_non_loopback: false,
            max_requests: None,
            max_sessions: DEFAULT_MAX_SESSIONS,
            import_paths: Vec::new(),
            prewarm: Vec::new(),
            prewarm_attr: None,
            cache_dir: None,
        };
        let err = validate_serve_args(&public_v4).expect_err("non-loopback listen must be rejected by default");
        assert!(err.to_string().contains("non-loopback"));

        let mut allowed = public_v4;
        allowed.allow_non_loopback = true;
        assert!(validate_serve_args(&allowed).is_ok());

        let loopback_v6 = EvalDaemonServeArgs {
            listen: "[::1]:0".parse().expect("valid IPv6 loopback"),
            allow_non_loopback: false,
            max_requests: None,
            max_sessions: DEFAULT_MAX_SESSIONS,
            import_paths: Vec::new(),
            prewarm: Vec::new(),
            prewarm_attr: None,
            cache_dir: None,
        };
        assert!(validate_serve_args(&loopback_v6).is_ok());

        let bad_sessions_zero = serve_args_loopback(0, None);
        assert!(validate_serve_args(&bad_sessions_zero).is_err());

        let bad_sessions_huge = serve_args_loopback(MAX_MAX_SESSIONS + 1, None);
        assert!(validate_serve_args(&bad_sessions_huge).is_err());

        let bad_max_requests = serve_args_loopback(DEFAULT_MAX_SESSIONS, Some(0));
        assert!(validate_serve_args(&bad_max_requests).is_err());
    }

    #[test]
    fn prewarm_serve_args_validation_enforces_bounds_and_attr() {
        // Reject > MAX_PREWARM_FILES (32).
        let mut too_many = serve_args_loopback(MAX_MAX_SESSIONS, None);
        too_many.prewarm = (0..=MAX_PREWARM_FILES).map(|idx| PathBuf::from(format!("f{idx}.ncl"))).collect();
        let err = validate_serve_args(&too_many).expect_err("prewarm > MAX_PREWARM_FILES must fail");
        assert!(err.to_string().contains("too many --prewarm"), "unexpected err: {err}");

        // Reject prewarm.len() > max_sessions.
        let mut exceeds_sessions = serve_args_loopback(2, None);
        exceeds_sessions.prewarm = vec![PathBuf::from("a.ncl"), PathBuf::from("b.ncl"), PathBuf::from("c.ncl")];
        let err = validate_serve_args(&exceeds_sessions).expect_err("prewarm > max_sessions must fail");
        assert!(err.to_string().contains("exceeds --max-sessions"), "unexpected err: {err}");

        // Reject invalid --prewarm-attr.
        for bad_attr in ["", ".foo", "foo.", "foo..bar", "foo\nbar"] {
            let mut invalid_attr = serve_args_loopback(4, None);
            invalid_attr.prewarm = vec![PathBuf::from("a.ncl")];
            invalid_attr.prewarm_attr = Some(bad_attr.to_string());
            let err = validate_serve_args(&invalid_attr).expect_err("invalid --prewarm-attr must fail");
            assert!(err.to_string().contains("--prewarm-attr"), "unexpected err for '{bad_attr}': {err}");
        }

        // Valid bounded prewarm + attr succeeds.
        let mut valid = serve_args_loopback(4, None);
        valid.prewarm = vec![PathBuf::from("a.ncl"), PathBuf::from("b.ncl")];
        valid.prewarm_attr = Some("packages.hello".to_string());
        assert!(validate_serve_args(&valid).is_ok());
    }

    #[test]
    fn warm_hit_rate_bps_integer_math_is_bounded_and_exact() {
        assert_eq!(compute_warm_hit_rate_bps(0, 0), 0);
        assert_eq!(compute_warm_hit_rate_bps(0, 5), 0);
        assert_eq!(compute_warm_hit_rate_bps(1, 1), 10_000);
        assert_eq!(compute_warm_hit_rate_bps(1, 2), 5_000);
        assert_eq!(compute_warm_hit_rate_bps(1, 3), 3_333);
        assert_eq!(compute_warm_hit_rate_bps(4, 9), 4_444);
        assert_eq!(compute_warm_hit_rate_bps(u64::MAX, u64::MAX), 10_000);
        assert_eq!(compute_warm_hit_rate_bps(10, 5), 10_000);
    }

    #[test]
    fn attr_segment_validation_fails_closed() {
        assert_eq!(parse_attr_segments("foo").expect("single"), vec!["foo".to_string()]);
        assert_eq!(parse_attr_segments("foo.bar.baz").expect("nested"), vec![
            "foo".to_string(),
            "bar".to_string(),
            "baz".to_string()
        ]);
        for invalid in ["", ".foo", "foo.", "foo..bar", "foo\nbar"] {
            assert!(parse_attr_segments(invalid).is_err(), "expected '{invalid}' to fail");
        }
    }

    #[tokio::test]
    async fn e2e_cold_eval_warm_hit_transitive_invalidation_incremental_roots_and_attr() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let leaf = dir.path().join("leaf.ncl");
        let mid = dir.path().join("mid.ncl");
        let entry = dir.path().join("entry.ncl");
        let alpha = dir.path().join("alpha.ncl");
        let beta = dir.path().join("beta.ncl");
        let manifest = dir.path().join("manifest.ncl");

        std::fs::write(&leaf, "{ value = 41 }\n").expect("write leaf");
        std::fs::write(&mid, "let l = import \"leaf.ncl\" in { doubled = l.value * 2 }\n").expect("write mid");
        std::fs::write(
            &entry,
            "let m = import \"mid.ncl\" in { answer = m.doubled + 1, nested = { tag = \"v1\", count = m.doubled } }\n",
        )
        .expect("write entry");
        std::fs::write(&alpha, "{ name = \"alpha\", version = 1 }\n").expect("write alpha");
        std::fs::write(&beta, "{ name = \"beta\", version = 10 }\n").expect("write beta");
        std::fs::write(&manifest, "{ alpha = import \"alpha.ncl\", beta = import \"beta.ncl\" }\n")
            .expect("write manifest");

        let args = serve_args_loopback(16, Some(9));
        let listener = bind_eval_daemon_listener(&args).await.expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener addr");
        let server_task = tokio::spawn(serve_on_listener(listener, args, None));

        // 1. Cold eval of transitive 3-file graph.
        let cold = send_query_request(addr, &make_query(&entry, None)).await.expect("cold query");
        assert!(cold.ok, "cold error: {:?}", cold.error);
        assert!(!cold.cache_hit);
        assert!(cold.re_evaluated);
        assert!(cold.tracked_files >= 3);
        let cold_json: serde_json::Value =
            serde_json::from_str(cold.output_json.as_deref().expect("cold output")).expect("valid json");
        assert_eq!(cold_json["answer"], 83);
        let cold_blake3 = cold.output_blake3.clone().expect("cold blake3");
        assert_eq!(cold_blake3.len(), 64);

        // 2. Warm hit (zero edits) -> bit-identical output & BLAKE3, much faster than cold!
        let warm = send_query_request(addr, &make_query(&entry, None)).await.expect("warm query");
        assert!(warm.ok);
        assert!(warm.cache_hit);
        assert!(!warm.re_evaluated);
        assert_eq!(warm.output_json, cold.output_json);
        assert_eq!(warm.output_blake3.as_deref(), Some(cold_blake3.as_str()));
        assert!(
            warm.eval_us < cold.eval_us,
            "expected warm hit ({}us) to be faster than cold eval ({}us)",
            warm.eval_us,
            cold.eval_us
        );
        eprintln!(
            "eval-daemon benchmark: cold_eval={}us ({}ms), warm_hit={}us ({}ms), speedup={:.1}x",
            cold.eval_us,
            cold.eval_ms,
            warm.eval_us,
            warm.eval_ms,
            cold.eval_us as f64 / warm.eval_us.max(1) as f64
        );

        // 3. Mutate transitive leaf.ncl -> automatic invalidation + fresh output + new BLAKE3.
        std::fs::write(&leaf, "{ value = 50 }\n").expect("mutate leaf");
        let after_edit = send_query_request(addr, &make_query(&entry, None)).await.expect("after edit query");
        assert!(after_edit.ok);
        assert!(!after_edit.cache_hit);
        assert!(after_edit.re_evaluated);
        assert!(
            after_edit.invalidated_files.iter().any(|path| path.ends_with("leaf.ncl")),
            "expected leaf.ncl in invalidated_files, got {:?}",
            after_edit.invalidated_files
        );
        let after_edit_json: serde_json::Value =
            serde_json::from_str(after_edit.output_json.as_deref().expect("edit output")).expect("valid json");
        assert_eq!(after_edit_json["answer"], 101);
        assert_ne!(after_edit.output_blake3, cold.output_blake3);

        // 4. Subsequent query on edited graph -> warm hit again!
        let warm_after_edit = send_query_request(addr, &make_query(&entry, None)).await.expect("warm after edit");
        assert!(warm_after_edit.ok);
        assert!(warm_after_edit.cache_hit);
        assert!(!warm_after_edit.re_evaluated);
        assert_eq!(warm_after_edit.output_json, after_edit.output_json);
        assert_eq!(warm_after_edit.output_blake3, after_edit.output_blake3);

        // 5. Dotted --attr projection (cold then warm).
        let attr_cold = send_query_request(addr, &make_query(&entry, Some("nested.count"))).await.expect("attr cold");
        assert!(attr_cold.ok);
        assert!(!attr_cold.cache_hit);
        assert_eq!(attr_cold.output_json.as_deref(), Some("100"));

        let attr_warm = send_query_request(addr, &make_query(&entry, Some("nested.count"))).await.expect("attr warm");
        assert!(attr_warm.ok);
        assert!(attr_warm.cache_hit);
        assert_eq!(attr_warm.output_json.as_deref(), Some("100"));

        // 6. Multi-root independent-import manifest -> edit 1 root -> unchanged root reused!
        let m_cold = send_query_request(addr, &make_query(&manifest, None)).await.expect("manifest cold");
        assert!(m_cold.ok);
        assert!(!m_cold.cache_hit);
        assert_eq!(m_cold.executed_roots, vec!["alpha".to_string(), "beta".to_string()]);

        std::fs::write(&alpha, "{ name = \"alpha\", version = 2 }\n").expect("mutate alpha only");
        let m_incr = send_query_request(addr, &make_query(&manifest, None)).await.expect("manifest incremental");
        assert!(m_incr.ok);
        assert!(!m_incr.cache_hit);
        assert!(m_incr.re_evaluated);
        assert_eq!(m_incr.reused_roots, vec!["beta".to_string()]);
        assert_eq!(m_incr.executed_roots, vec!["alpha".to_string()]);
        let m_val: serde_json::Value =
            serde_json::from_str(m_incr.output_json.as_deref().expect("manifest json")).expect("valid json");
        assert_eq!(m_val["alpha"]["version"], 2);
        assert_eq!(m_val["beta"]["version"], 10);

        let m_warm = send_query_request(addr, &make_query(&manifest, None)).await.expect("manifest warm");
        assert!(m_warm.ok);
        assert!(m_warm.cache_hit);
        assert_eq!(m_warm.output_blake3, m_incr.output_blake3);

        let summary = server_task.await.expect("server join").expect("server clean exit");
        assert_eq!(summary.total_queries, 9);
        assert_eq!(summary.warm_hits, 4);
        assert_eq!(summary.cold_evals, 3);
        assert_eq!(summary.incremental_re_evals, 2);
        assert_eq!(summary.failed_queries, 0);
        assert!(summary.median_warm_hit_us.is_some());
    }

    #[tokio::test]
    async fn e2e_syntax_error_and_deleted_import_fail_closed_and_recover_cleanly() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let dep = dir.path().join("dep.ncl");
        let main = dir.path().join("main.ncl");
        let healthy = dir.path().join("healthy.ncl");

        std::fs::write(&dep, "{ v = 1 }\n").expect("write dep");
        std::fs::write(&main, "let d = import \"dep.ncl\" in { out = d.v }\n").expect("write main");
        std::fs::write(&healthy, "{ ok = true }\n").expect("write healthy");

        let args = serve_args_loopback(8, Some(6));
        let listener = bind_eval_daemon_listener(&args).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(serve_on_listener(listener, args, None));

        // 1. Valid cold eval.
        let r1 = send_query_request(addr, &make_query(&main, None)).await.expect("r1");
        assert!(r1.ok);
        assert_eq!(r1.output_json.as_deref(), Some(r#"{"out":1}"#));

        // 2. Introduce syntax error -> fail closed with structured error.
        std::fs::write(&dep, "{ v = ").expect("write broken syntax");
        let r2 = send_query_request(addr, &make_query(&main, None)).await.expect("r2");
        assert!(!r2.ok);
        assert!(r2.output_json.is_none());
        assert!(r2.error.is_some());

        // 3. Unrelated healthy file still evaluates cleanly (daemon not poisoned!).
        let r3 = send_query_request(addr, &make_query(&healthy, None)).await.expect("r3");
        assert!(r3.ok);
        assert_eq!(r3.output_json.as_deref(), Some(r#"{"ok":true}"#));

        // 4. Delete imported file -> fail closed with structured error.
        std::fs::remove_file(&dep).expect("remove dep");
        let r4 = send_query_request(addr, &make_query(&main, None)).await.expect("r4");
        assert!(!r4.ok);
        assert!(r4.error.is_some());

        // 5. Repair imported file -> clean recovery!
        std::fs::write(&dep, "{ v = 99 }\n").expect("repair dep");
        let r5 = send_query_request(addr, &make_query(&main, None)).await.expect("r5");
        assert!(r5.ok, "recovery failed: {:?}", r5.error);
        assert!(!r5.cache_hit);
        assert_eq!(r5.output_json.as_deref(), Some(r#"{"out":99}"#));

        // 6. Warm hit after recovery!
        let r6 = send_query_request(addr, &make_query(&main, None)).await.expect("r6");
        assert!(r6.ok);
        assert!(r6.cache_hit);
        assert_eq!(r6.output_json.as_deref(), Some(r#"{"out":99}"#));

        let summary = server_task.await.expect("join").expect("summary");
        assert_eq!(summary.total_queries, 6);
        assert_eq!(summary.failed_queries, 2);
        assert_eq!(summary.warm_hits, 1);
    }

    #[tokio::test]
    async fn e2e_max_sessions_lru_eviction_and_max_requests_exact_shutdown() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let a = dir.path().join("a.ncl");
        let b = dir.path().join("b.ncl");
        let c = dir.path().join("c.ncl");
        std::fs::write(&a, "{ id = \"a\" }\n").expect("write a");
        std::fs::write(&b, "{ id = \"b\" }\n").expect("write b");
        std::fs::write(&c, "{ id = \"c\" }\n").expect("write c");

        let args = serve_args_loopback(2, Some(6));
        let listener = bind_eval_daemon_listener(&args).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(serve_on_listener(listener, args, None));

        // 1. Cold A
        let q1 = send_query_request(addr, &make_query(&a, None)).await.expect("q1");
        assert!(q1.ok && !q1.cache_hit);
        // 2. Cold B (cache now holds {A, B})
        let q2 = send_query_request(addr, &make_query(&b, None)).await.expect("q2");
        assert!(q2.ok && !q2.cache_hit);
        // 3. Warm A (refreshes A's LRU timestamp; B is now LRU)
        let q3 = send_query_request(addr, &make_query(&a, None)).await.expect("q3");
        assert!(q3.ok && q3.cache_hit);
        // 4. Cold C (evicts LRU = B; cache now holds {A, C})
        let q4 = send_query_request(addr, &make_query(&c, None)).await.expect("q4");
        assert!(q4.ok && !q4.cache_hit);
        // 5. Warm A (proves A survived!)
        let q5 = send_query_request(addr, &make_query(&a, None)).await.expect("q5");
        assert!(q5.ok && q5.cache_hit);
        // 6. Cold B (proves B was evicted; evicts C!)
        let q6 = send_query_request(addr, &make_query(&b, None)).await.expect("q6");
        assert!(q6.ok && !q6.cache_hit);

        let summary = server_task.await.expect("join").expect("summary");
        assert_eq!(summary.total_queries, 6);
        assert_eq!(summary.warm_hits, 2);
        assert_eq!(summary.cold_evals, 4);
        assert_eq!(summary.sessions_evicted, 2);
        assert_eq!(summary.active_sessions, 2);
        assert_eq!(summary.failed_queries, 0);
    }

    #[tokio::test]
    async fn e2e_oversized_and_malformed_frames_fail_closed_without_poisoning_daemon() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let entry = dir.path().join("good.ncl");
        std::fs::write(&entry, "{ status = \"ok\" }\n").expect("write good");

        let args = serve_args_loopback(4, Some(3));
        let listener = bind_eval_daemon_listener(&args).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(serve_on_listener(listener, args, None));

        // 1. Oversized frame (> 16 MiB) -> rejected cleanly with structured error.
        {
            let mut stream = TcpStream::connect(addr).await.expect("connect oversized");
            let oversized = vec![b'a'; MAX_FRAME_BYTES + 64];
            let _ = stream.write_all(&oversized).await;
            let _ = stream.flush().await;
            let mut reader = BufReader::new(stream);
            let line = read_bounded_frame_line(&mut reader, MAX_FRAME_BYTES)
                .await
                .expect("read error response")
                .expect("non-empty error response");
            let resp: EvalDaemonResponse = serde_json::from_slice(&line).expect("decode error response");
            assert!(!resp.ok);
            assert!(
                resp.error.as_deref().is_some_and(|msg| msg.contains("maximum allowed size")),
                "unexpected error: {:?}",
                resp.error
            );
        }

        // 2. Malformed JSON frame -> rejected cleanly.
        {
            let mut stream = TcpStream::connect(addr).await.expect("connect malformed");
            stream.write_all(b"{not-valid-json\n").await.expect("write malformed");
            stream.flush().await.expect("flush malformed");
            let mut reader = BufReader::new(stream);
            let line = read_bounded_frame_line(&mut reader, MAX_FRAME_BYTES)
                .await
                .expect("read malformed response")
                .expect("non-empty malformed response");
            let resp: EvalDaemonResponse = serde_json::from_slice(&line).expect("decode malformed response");
            assert!(!resp.ok);
            assert!(resp.error.as_deref().is_some_and(|msg| msg.contains("invalid JSON")));
        }

        // 3. Valid query succeeds cleanly right after protocol violations!
        let valid = send_query_request(addr, &make_query(&entry, None)).await.expect("valid query");
        assert!(valid.ok);
        assert_eq!(valid.output_json.as_deref(), Some(r#"{"status":"ok"}"#));

        let summary = server_task.await.expect("join").expect("summary");
        assert_eq!(summary.total_queries, 3);
        assert_eq!(summary.failed_queries, 2);
        assert_eq!(summary.cold_evals, 1);
    }

    #[tokio::test]
    async fn e2e_ping_reports_live_telemetry_before_and_after_cold_and_warm_queries() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let entry = dir.path().join("ping_target.ncl");
        std::fs::write(&entry, "{ greeting = \"hello\", count = 42 }\n").expect("write entry");

        let args = serve_args_loopback(8, None);
        let listener = bind_eval_daemon_listener(&args).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let shutdown = Arc::new(Notify::new());
        let server_task = tokio::spawn(serve_on_listener(listener, args, Some(Arc::clone(&shutdown))));

        // 1. Ping before any queries: alive, zero queries, zero sessions.
        let before = send_ping_request(addr).await.expect("ping before queries");
        assert_eq!(before.schema, EVAL_DAEMON_PING_SCHEMA);
        assert!(before.ok);
        assert_eq!(before.listen, addr.to_string());
        assert_eq!(before.total_queries, 0);
        assert_eq!(before.warm_hits, 0);
        assert_eq!(before.cold_evals, 0);
        assert_eq!(before.incremental_re_evals, 0);
        assert_eq!(before.failed_queries, 0);
        assert_eq!(before.active_sessions, 0);
        assert_eq!(before.max_sessions, 8);
        assert_eq!(before.sessions_evicted, 0);
        assert_eq!(before.median_warm_hit_us, None);

        // 2. Cold evaluation query (legacy frame without "op" field).
        let cold = send_query_request(addr, &make_query(&entry, None)).await.expect("cold query");
        assert!(cold.ok);
        assert!(!cold.cache_hit);

        // 3. Ping after cold eval: active_sessions == 1, cold_evals == 1, warm_hits == 0.
        let after_cold = send_ping_request(addr).await.expect("ping after cold");
        assert!(after_cold.ok);
        assert_eq!(after_cold.total_queries, 1);
        assert_eq!(after_cold.cold_evals, 1);
        assert_eq!(after_cold.warm_hits, 0);
        assert_eq!(after_cold.active_sessions, 1);
        assert_eq!(after_cold.max_sessions, 8);
        assert_eq!(after_cold.median_warm_hit_us, None);

        // 4. Warm evaluation query.
        let warm = send_query_request(addr, &make_query(&entry, None)).await.expect("warm query");
        assert!(warm.ok);
        assert!(warm.cache_hit);
        assert_eq!(warm.output_json, cold.output_json);

        // 5. Ping after warm query: active_sessions == 1, warm_hits == 1, cold_evals == 1, ok == true.
        let after_warm = send_ping_request(addr).await.expect("ping after warm");
        assert_eq!(after_warm.schema, EVAL_DAEMON_PING_SCHEMA);
        assert!(after_warm.ok);
        assert_eq!(after_warm.listen, addr.to_string());
        assert!(after_warm.uptime_ms >= before.uptime_ms);
        assert_eq!(after_warm.total_queries, 2);
        assert_eq!(after_warm.warm_hits, 1);
        assert_eq!(after_warm.cold_evals, 1);
        assert_eq!(after_warm.incremental_re_evals, 0);
        assert_eq!(after_warm.failed_queries, 0);
        assert_eq!(after_warm.active_sessions, 1);
        assert_eq!(after_warm.max_sessions, 8);
        assert_eq!(after_warm.sessions_evicted, 0);
        assert!(after_warm.median_warm_hit_us.is_some());

        shutdown.notify_waiters();
        let summary = server_task.await.expect("join").expect("summary");
        assert_eq!(summary.total_queries, 2);
        assert_eq!(summary.warm_hits, 1);
        assert_eq!(summary.cold_evals, 1);
        assert_eq!(summary.active_sessions, 1);
    }

    #[tokio::test]
    async fn e2e_ping_does_not_consume_max_requests_and_explicit_op_eval_works() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let entry = dir.path().join("op_compat.ncl");
        std::fs::write(&entry, "{ ok = true }\n").expect("write entry");

        let args = serve_args_loopback(4, Some(2));
        let listener = bind_eval_daemon_listener(&args).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(serve_on_listener(listener, args, None));

        // Multiple pings (both full schema and minimal `{"op":"ping"}`) must NOT consume max_requests.
        let p1 = send_ping_request(addr).await.expect("ping 1");
        assert!(p1.ok);
        assert_eq!(p1.total_queries, 0);

        {
            let mut stream = TcpStream::connect(addr).await.expect("connect minimal ping");
            stream.write_all(b"{\"op\":\"ping\"}\n").await.expect("write minimal ping");
            stream.flush().await.expect("flush minimal ping");
            let mut reader = BufReader::new(stream);
            let line = read_bounded_frame_line(&mut reader, MAX_FRAME_BYTES)
                .await
                .expect("read minimal ping")
                .expect("non-empty minimal ping");
            let resp: EvalDaemonPingResponse = serde_json::from_slice(&line).expect("decode minimal ping");
            assert_eq!(resp.schema, EVAL_DAEMON_PING_SCHEMA);
            assert!(resp.ok);
            assert_eq!(resp.total_queries, 0);
        }

        // Request 1/2: explicit `"op": "eval"` wire frame.
        {
            let explicit_eval = serde_json::json!({
                "schema": EVAL_DAEMON_REQUEST_SCHEMA,
                "op": "eval",
                "entry": entry,
                "attr": null,
                "import_paths": [],
            });
            let frame = send_wire_request_frame(addr, &explicit_eval).await.expect("explicit op eval");
            let resp: EvalDaemonResponse = serde_json::from_slice(&frame).expect("decode explicit op eval");
            assert!(resp.ok);
            assert!(!resp.cache_hit);
            assert_eq!(resp.output_json.as_deref(), Some(r#"{"ok":true}"#));
        }

        // Interleaved ping sees 1 cold eval and still does not consume request slot 2/2.
        let p2 = send_ping_request(addr).await.expect("ping 2");
        assert!(p2.ok);
        assert_eq!(p2.total_queries, 1);
        assert_eq!(p2.cold_evals, 1);
        assert_eq!(p2.active_sessions, 1);

        // Request 2/2: legacy query without `"op"` triggers warm hit and exact `--max-requests` exit.
        let warm = send_query_request(addr, &make_query(&entry, None)).await.expect("warm query");
        assert!(warm.ok);
        assert!(warm.cache_hit);

        let summary = server_task.await.expect("join").expect("summary");
        assert_eq!(summary.total_queries, 2);
        assert_eq!(summary.cold_evals, 1);
        assert_eq!(summary.warm_hits, 1);
    }

    #[tokio::test]
    async fn e2e_ping_fails_closed_on_unreachable_server_and_invalid_ops() {
        // 1. Unreachable server (ephemeral loopback port immediately closed).
        let ephemeral = TcpListener::bind("127.0.0.1:0").await.expect("bind ephemeral");
        let closed_addr = ephemeral.local_addr().expect("ephemeral addr");
        drop(ephemeral);

        let err = send_ping_request(closed_addr).await.expect_err("unreachable server must fail closed");
        assert!(err.to_string().contains("connecting to eval-daemon"), "unexpected unreachable error: {err}");

        // 2. Unsupported `"op"` and wrong ping schema fail closed without poisoning the daemon.
        let args = serve_args_loopback(4, Some(2));
        let listener = bind_eval_daemon_listener(&args).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(serve_on_listener(listener, args, None));

        let bad_op = serde_json::json!({ "op": "shutdown" });
        let bad_op_frame = send_wire_request_frame(addr, &bad_op).await.expect("bad op frame");
        let bad_op_resp: EvalDaemonResponse = serde_json::from_slice(&bad_op_frame).expect("decode bad op");
        assert!(!bad_op_resp.ok);
        assert!(
            bad_op_resp.error.as_deref().is_some_and(|msg| msg.contains("unsupported op")),
            "unexpected bad op error: {:?}",
            bad_op_resp.error
        );

        let bad_schema = serde_json::json!({ "schema": "mantle.eval-daemon.request.v999", "op": "ping" });
        let bad_schema_frame = send_wire_request_frame(addr, &bad_schema).await.expect("bad schema frame");
        let bad_schema_resp: EvalDaemonResponse = serde_json::from_slice(&bad_schema_frame).expect("decode bad schema");
        assert!(!bad_schema_resp.ok);
        assert!(
            bad_schema_resp.error.as_deref().is_some_and(|msg| msg.contains("unsupported request schema")),
            "unexpected bad schema error: {:?}",
            bad_schema_resp.error
        );

        let summary = server_task.await.expect("join").expect("summary");
        assert_eq!(summary.total_queries, 2);
        assert_eq!(summary.failed_queries, 2);
        assert_eq!(summary.warm_hit_rate_bps, 0);
        assert_eq!(summary.prewarmed_sessions, 0);
        assert_eq!(summary.prewarm_duration_us, 0);
    }

    #[tokio::test]
    async fn e2e_prewarm_serves_first_query_warm_and_reports_telemetry() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let leaf = dir.path().join("leaf.ncl");
        let entry = dir.path().join("entry.ncl");
        std::fs::write(&leaf, "{ factor = 6 }\n").expect("write leaf");
        std::fs::write(&entry, "let l = import \"leaf.ncl\" in { answer = l.factor * 7 }\n").expect("write entry");

        let mut args = serve_args_loopback(8, Some(1));
        args.prewarm = vec![entry.clone()];

        let engine = prepare_eval_daemon_engine(&args).await.expect("prewarm engine");
        let listener = bind_eval_daemon_listener(&args).await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let ready = engine.ready_notice(addr, args.max_requests);
        assert_eq!(ready.schema, EVAL_DAEMON_READY_SCHEMA);
        assert_eq!(ready.prewarmed_sessions, 1);
        assert!(ready.prewarm_duration_us > 0 || ready.prewarmed_sessions == 1);

        let server_task = tokio::spawn(serve_on_listener_with_engine(listener, args, engine, None));

        // Ping before any client query: prewarmed_sessions == 1, active_sessions == 1,
        // zero client queries, zero warm hits, warm_hit_rate_bps == 0.
        let before = send_ping_request(addr).await.expect("ping before query");
        assert!(before.ok);
        assert_eq!(before.prewarmed_sessions, 1);
        assert_eq!(before.prewarm_duration_us, ready.prewarm_duration_us);
        assert_eq!(before.active_sessions, 1);
        assert_eq!(before.total_queries, 0);
        assert_eq!(before.warm_hits, 0);
        assert_eq!(before.cold_evals, 0);
        assert_eq!(before.warm_hit_rate_bps, 0);

        // Very first client query MUST be an immediate warm cache hit!
        let first = send_query_request(addr, &make_query(&entry, None)).await.expect("first query");
        assert!(first.ok, "first query error: {:?}", first.error);
        assert!(first.cache_hit, "prewarmed entry must hit cache on first query");
        assert!(!first.re_evaluated);
        assert_eq!(first.output_json.as_deref(), Some(r#"{"answer":42}"#));

        let summary = server_task.await.expect("join").expect("summary");
        assert_eq!(summary.total_queries, 1);
        assert_eq!(summary.warm_hits, 1);
        assert_eq!(summary.cold_evals, 0);
        assert_eq!(summary.incremental_re_evals, 0);
        assert_eq!(summary.failed_queries, 0);
        assert_eq!(summary.prewarmed_sessions, 1);
        assert_eq!(summary.prewarm_duration_us, ready.prewarm_duration_us);
        assert_eq!(summary.warm_hit_rate_bps, 10_000);
        assert!(summary.uptime_ms >= before.uptime_ms);
    }

    #[tokio::test]
    async fn e2e_prewarm_with_attr_and_disk_edit_invalidates_cleanly() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let entry = dir.path().join("attr_prewarm.ncl");
        std::fs::write(&entry, "{ nested = { value = 100 } }\n").expect("write entry");

        let mut args = serve_args_loopback(8, Some(2));
        args.prewarm = vec![entry.clone()];
        args.prewarm_attr = Some("nested.value".to_string());

        let listener = bind_eval_daemon_listener(&args).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(serve_on_listener(listener, args, None));

        // 1. First client query matching --prewarm-attr gets warm hit!
        let hit = send_query_request(addr, &make_query(&entry, Some("nested.value"))).await.expect("warm hit");
        assert!(hit.ok);
        assert!(hit.cache_hit);
        assert_eq!(hit.output_json.as_deref(), Some("100"));

        let mid_ping = send_ping_request(addr).await.expect("mid ping");
        assert_eq!(mid_ping.prewarmed_sessions, 1);
        assert_eq!(mid_ping.total_queries, 1);
        assert_eq!(mid_ping.warm_hits, 1);
        assert_eq!(mid_ping.cold_evals, 0);
        assert_eq!(mid_ping.warm_hit_rate_bps, 10_000);

        // 2. Edit file on disk -> invalidates prewarmed cache cleanly (cache_hit == false).
        std::fs::write(&entry, "{ nested = { value = 250 } }\n").expect("mutate entry");
        let after_edit = send_query_request(addr, &make_query(&entry, Some("nested.value"))).await.expect("after edit");
        assert!(after_edit.ok);
        assert!(!after_edit.cache_hit, "edited prewarmed file must invalidate cleanly");
        assert!(after_edit.re_evaluated);
        assert_eq!(after_edit.output_json.as_deref(), Some("250"));
        assert!(
            after_edit.invalidated_files.iter().any(|path| path.ends_with("attr_prewarm.ncl")),
            "expected attr_prewarm.ncl in invalidated_files, got {:?}",
            after_edit.invalidated_files
        );

        let summary = server_task.await.expect("join").expect("summary");
        assert_eq!(summary.total_queries, 2);
        assert_eq!(summary.warm_hits, 1);
        assert_eq!(summary.cold_evals, 0);
        assert_eq!(summary.incremental_re_evals, 1);
        assert_eq!(summary.prewarmed_sessions, 1);
        assert_eq!(summary.warm_hit_rate_bps, 5_000);
        assert!(summary.uptime_ms >= mid_ping.uptime_ms);
    }

    #[tokio::test]
    async fn e2e_prewarm_fails_closed_on_missing_or_invalid_nickel_file() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let missing = dir.path().join("does_not_exist.ncl");
        let broken = dir.path().join("broken.ncl");
        std::fs::write(&broken, "{ unclosed = ").expect("write broken");

        // 1. Missing prewarm file fails closed before serving.
        let mut missing_args = serve_args_loopback(4, Some(1));
        missing_args.prewarm = vec![missing.clone()];
        let missing_listener = bind_eval_daemon_listener(&missing_args).await.expect("bind");
        let missing_err = serve_on_listener(missing_listener, missing_args, None)
            .await
            .expect_err("missing prewarm file must fail closed");
        assert!(
            missing_err.to_string().contains("does_not_exist.ncl"),
            "error should name failing prewarm file: {missing_err}"
        );

        // 2. Invalid Nickel syntax in prewarm file fails closed before serving.
        let mut broken_args = serve_args_loopback(4, Some(1));
        broken_args.prewarm = vec![broken.clone()];
        let broken_listener = bind_eval_daemon_listener(&broken_args).await.expect("bind");
        let broken_err = serve_on_listener(broken_listener, broken_args, None)
            .await
            .expect_err("broken prewarm Nickel file must fail closed");
        assert!(
            broken_err.to_string().contains("broken.ncl"),
            "error should name failing prewarm file: {broken_err}"
        );
    }

    #[tokio::test]
    async fn e2e_concurrent_distinct_queries_evaluate_in_parallel_and_coalesce_duplicates() {
        assert_eq!(DEFAULT_MAX_SESSIONS, 256);
        assert_eq!(MAX_MAX_SESSIONS, 1_024);

        let dir = tempfile::tempdir().expect("create tempdir");
        let shared = dir.path().join("shared.ncl");
        std::fs::write(&shared, "{ base = 100 }\n").expect("write shared");

        const DISTINCT_CLIENTS: usize = 8;
        const DUPLICATE_COALESCE_CLIENTS: usize = 4;
        let mut entries = Vec::with_capacity(DISTINCT_CLIENTS);
        for idx in 0..DISTINCT_CLIENTS {
            let path = dir.path().join(format!("unit_{idx}.ncl"));
            std::fs::write(
                &path,
                format!("let s = import \"shared.ncl\" in {{ id = {idx}, answer = s.base + {} }}\n", idx * 10),
            )
            .expect("write unit file");
            entries.push(path);
        }
        let coalesced_entry = dir.path().join("coalesced.ncl");
        std::fs::write(
            &coalesced_entry,
            "let s = import \"shared.ncl\" in { tag = \"coalesced\", answer = s.base + 77 }\n",
        )
        .expect("write coalesced file");

        let total_expected_requests =
            u64::try_from(DISTINCT_CLIENTS * 2 + DUPLICATE_COALESCE_CLIENTS).expect("request count fits u64");
        let args = serve_args_loopback(DEFAULT_MAX_SESSIONS, Some(total_expected_requests));
        let listener = bind_eval_daemon_listener(&args).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(serve_on_listener(listener, args, None));

        // Wave 1: 8 distinct files queried concurrently over loopback TCP.
        let mut wave1_tasks = JoinSet::new();
        for (idx, path) in entries.iter().cloned().enumerate() {
            wave1_tasks.spawn(async move {
                let resp = send_query_request(addr, &make_query(&path, None)).await.expect("wave1 query");
                (idx, resp)
            });
        }
        let mut wave1_results: BTreeMap<usize, EvalDaemonResponse> = BTreeMap::new();
        while let Some(joined) = wave1_tasks.join_next().await {
            let (idx, resp) = joined.expect("wave1 task join");
            assert!(resp.ok, "wave1 unit_{idx} failed: {:?}", resp.error);
            assert!(!resp.cache_hit, "wave1 unit_{idx} must be cold");
            assert!(resp.re_evaluated, "wave1 unit_{idx} must re_evaluated");
            let parsed: serde_json::Value =
                serde_json::from_str(resp.output_json.as_deref().expect("wave1 output_json")).expect("valid json");
            assert_eq!(parsed["id"], idx);
            assert_eq!(parsed["answer"], 100 + idx * 10);
            assert_eq!(resp.output_blake3.as_deref().map(str::len), Some(64));
            wave1_results.insert(idx, resp);
        }
        assert_eq!(wave1_results.len(), DISTINCT_CLIENTS);

        // Live ping sees all 8 distinct warm sessions without eviction.
        let mid_ping = send_ping_request(addr).await.expect("mid ping");
        assert!(mid_ping.ok);
        assert_eq!(mid_ping.active_sessions, DISTINCT_CLIENTS);
        assert_eq!(mid_ping.max_sessions, DEFAULT_MAX_SESSIONS);
        assert_eq!(mid_ping.cold_evals, u64::try_from(DISTINCT_CLIENTS).expect("fits u64"));
        assert_eq!(mid_ping.warm_hits, 0);
        assert_eq!(mid_ping.sessions_evicted, 0);

        // Wave 2: all 8 distinct files queried concurrently again -> 100% warm hits with bit-identical
        // results.
        let mut wave2_tasks = JoinSet::new();
        for (idx, path) in entries.iter().cloned().enumerate() {
            wave2_tasks.spawn(async move {
                let resp = send_query_request(addr, &make_query(&path, None)).await.expect("wave2 query");
                (idx, resp)
            });
        }
        while let Some(joined) = wave2_tasks.join_next().await {
            let (idx, resp) = joined.expect("wave2 task join");
            assert!(resp.ok, "wave2 unit_{idx} failed: {:?}", resp.error);
            assert!(resp.cache_hit, "wave2 unit_{idx} must be a warm hit");
            assert!(!resp.re_evaluated, "wave2 unit_{idx} must not re-evaluate");
            let cold = &wave1_results[&idx];
            assert_eq!(resp.output_json, cold.output_json);
            assert_eq!(resp.output_blake3, cold.output_blake3);
        }

        // Wave 3: 4 concurrent queries for the same fresh SessionKey coalesce cleanly (1 cold + 3 warm
        // hits).
        let mut wave3_tasks = JoinSet::new();
        for _ in 0..DUPLICATE_COALESCE_CLIENTS {
            let path = coalesced_entry.clone();
            wave3_tasks
                .spawn(async move { send_query_request(addr, &make_query(&path, None)).await.expect("wave3 query") });
        }
        let mut coalesced_cold = 0_usize;
        let mut coalesced_warm = 0_usize;
        let mut expected_blake3: Option<String> = None;
        while let Some(joined) = wave3_tasks.join_next().await {
            let resp = joined.expect("wave3 task join");
            assert!(resp.ok, "wave3 coalesced query failed: {:?}", resp.error);
            let parsed: serde_json::Value =
                serde_json::from_str(resp.output_json.as_deref().expect("wave3 output_json")).expect("valid json");
            assert_eq!(parsed["tag"], "coalesced");
            assert_eq!(parsed["answer"], 177);
            let digest = resp.output_blake3.clone().expect("wave3 blake3");
            if let Some(prev) = &expected_blake3 {
                assert_eq!(&digest, prev);
            } else {
                expected_blake3 = Some(digest);
            }
            if resp.cache_hit {
                coalesced_warm += 1;
            } else {
                coalesced_cold += 1;
            }
        }
        assert_eq!(coalesced_cold, 1, "concurrent identical key must cold-eval exactly once");
        assert_eq!(
            coalesced_warm,
            DUPLICATE_COALESCE_CLIENTS - 1,
            "duplicate concurrent queries must coalesce onto warm cache hits"
        );

        let summary = server_task.await.expect("server join").expect("server clean exit");
        assert_eq!(summary.total_queries, total_expected_requests);
        assert_eq!(summary.active_sessions, DISTINCT_CLIENTS + 1);
        assert_eq!(summary.cold_evals, u64::try_from(DISTINCT_CLIENTS + 1).expect("fits u64"));
        assert_eq!(
            summary.warm_hits,
            u64::try_from(DISTINCT_CLIENTS + DUPLICATE_COALESCE_CLIENTS - 1).expect("fits u64")
        );
        assert_eq!(summary.failed_queries, 0);
        assert_eq!(summary.sessions_evicted, 0);
        assert!(summary.median_warm_hit_us.is_some());
    }

    #[tokio::test]
    async fn e2e_persistent_l2_disk_cache_survives_daemon_restart_invalidates_leaf_and_heals_corruption() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let cache_dir = dir.path().join("l2-cache");
        let leaf = dir.path().join("leaf.ncl");
        let mid = dir.path().join("mid.ncl");
        let entry = dir.path().join("entry.ncl");

        std::fs::write(&leaf, "{ base = 20, items = std.array.generate (fun i => i * 2) 32 }\n").expect("write leaf");
        std::fs::write(
            &mid,
            "let l = import \"leaf.ncl\" in { sum = std.array.fold_left (+) 0 l.items, b = l.base }\n",
        )
        .expect("write mid");
        std::fs::write(&entry, "let m = import \"mid.ncl\" in { total = m.sum + m.b }\n").expect("write entry");

        // Daemon 1: cold eval populates L2 persistent disk cache.
        let mut args1 = serve_args_loopback(8, Some(1));
        args1.cache_dir = Some(cache_dir.clone());
        let listener1 = bind_eval_daemon_listener(&args1).await.expect("bind d1");
        let addr1 = listener1.local_addr().expect("addr1");
        let task1 = tokio::spawn(serve_on_listener(listener1, args1, None));

        let cold = send_query_request(addr1, &make_query(&entry, None)).await.expect("cold query");
        assert!(cold.ok, "cold error: {:?}", cold.error);
        assert!(!cold.cache_hit);
        assert!(cold.re_evaluated);
        let summary1 = task1.await.expect("join d1").expect("summary1");
        assert_eq!(summary1.cold_evals, 1);
        assert_eq!(summary1.disk_cache_hits, 0);

        // Daemon 2 (brand new instance after restart!): hits persistent L2 disk cache immediately!
        let mut args2 = serve_args_loopback(8, Some(2));
        args2.cache_dir = Some(cache_dir.clone());
        let listener2 = bind_eval_daemon_listener(&args2).await.expect("bind d2");
        let addr2 = listener2.local_addr().expect("addr2");
        let task2 = tokio::spawn(serve_on_listener(listener2, args2, None));

        let warm_after_restart = send_query_request(addr2, &make_query(&entry, None)).await.expect("warm restart");
        assert!(warm_after_restart.ok);
        assert!(warm_after_restart.cache_hit, "restarted daemon must hit persistent L2 disk cache");
        assert!(!warm_after_restart.re_evaluated);
        assert_eq!(warm_after_restart.output_json, cold.output_json);
        assert_eq!(warm_after_restart.output_blake3, cold.output_blake3);

        // Mutate leaf.ncl -> immediate invalidation and fresh output!
        std::fs::write(&leaf, "{ base = 99, items = std.array.generate (fun i => i * 2) 32 }\n").expect("mutate leaf");
        let after_leaf_edit = send_query_request(addr2, &make_query(&entry, None)).await.expect("after leaf edit");
        assert!(after_leaf_edit.ok);
        assert!(!after_leaf_edit.cache_hit);
        assert!(after_leaf_edit.re_evaluated);
        assert_ne!(after_leaf_edit.output_json, cold.output_json);
        assert!(
            after_leaf_edit.invalidated_files.iter().any(|p| p.ends_with("leaf.ncl")),
            "expected leaf.ncl in invalidated_files, got {:?}",
            after_leaf_edit.invalidated_files
        );

        let summary2 = task2.await.expect("join d2").expect("summary2");
        assert_eq!(summary2.warm_hits, 1);
        assert_eq!(summary2.disk_cache_hits, 1);
        assert_eq!(summary2.cold_evals, 0);
        assert_eq!(summary2.incremental_re_evals, 1);

        // Corrupt every .depgraph.json file in cache_dir -> Daemon 3 fails closed, recomputes, and
        // self-heals!
        for entry_res in std::fs::read_dir(&cache_dir).expect("read cache_dir") {
            let p = entry_res.expect("dir entry").path();
            if p.extension().and_then(|e| e.to_str()) == Some("json") {
                std::fs::write(&p, b"{corrupt-snapshot").expect("corrupt snapshot");
            }
        }
        let mut args3 = serve_args_loopback(8, Some(1));
        args3.cache_dir = Some(cache_dir.clone());
        let listener3 = bind_eval_daemon_listener(&args3).await.expect("bind d3");
        let addr3 = listener3.local_addr().expect("addr3");
        let task3 = tokio::spawn(serve_on_listener(listener3, args3, None));

        let healed = send_query_request(addr3, &make_query(&entry, None)).await.expect("healed query");
        assert!(healed.ok);
        assert!(!healed.cache_hit, "corrupt disk snapshot must fail closed into fresh eval");
        assert_eq!(healed.output_json, after_leaf_edit.output_json);
        let summary3 = task3.await.expect("join d3").expect("summary3");
        assert_eq!(summary3.corrupt_disk_entries, 1);
        assert_eq!(summary3.cold_evals, 1);
    }

    #[test]
    fn parallel_batch_and_parallel_prewarm_match_sequential_identically() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let cache_dir = dir.path().join("batch-cache");
        let shared = dir.path().join("shared.ncl");
        std::fs::write(&shared, "{ multiplier = 5 }\n").expect("write shared");

        let mut requests = Vec::new();
        let mut entries = Vec::new();
        for idx in 0..6_usize {
            let p = dir.path().join(format!("host_{idx}.ncl"));
            std::fs::write(
                &p,
                format!("let s = import \"shared.ncl\" in {{ host = {idx}, val = {idx} * s.multiplier }}\n"),
            )
            .expect("write host");
            entries.push(p.clone());
            requests.push(make_query(&p, None));
        }

        let seq_engine = EvalDaemonEngine::new(16, Vec::new()).expect("seq engine");
        let seq_results: Vec<EvalDaemonResponse> =
            requests.iter().map(|req| seq_engine.evaluate_request(req)).collect();

        let par_engine =
            EvalDaemonEngine::new_with_cache_dir(16, Vec::new(), Some(cache_dir.clone())).expect("par engine");
        let par_results = par_engine.evaluate_batch_parallel(&requests, Some(4));
        assert_eq!(par_results.len(), seq_results.len());
        for (idx, (par, seq)) in par_results.iter().zip(&seq_results).enumerate() {
            assert!(par.ok, "parallel error at {idx}: {:?}", par.error);
            assert_eq!(par.output_json, seq.output_json, "mismatch at {idx}");
            assert_eq!(par.output_blake3, seq.output_blake3, "digest mismatch at {idx}");
        }

        // Parallel prewarm on a brand-new engine backed by the same L2 cache_dir hydrates all 6 entries
        // cleanly.
        let mut prewarm_engine =
            EvalDaemonEngine::new_with_cache_dir(16, Vec::new(), Some(cache_dir)).expect("prewarm engine");
        prewarm_engine.prewarm_entries(&entries, None).expect("parallel prewarm");
        for (idx, req) in requests.iter().enumerate() {
            let hit = prewarm_engine.evaluate_request(req);
            assert!(hit.ok && hit.cache_hit, "prewarmed entry {idx} must hit warm");
            assert_eq!(hit.output_json, seq_results[idx].output_json);
        }
    }

    #[cfg(unix)]
    #[test]
    fn validate_serve_args_rejects_symlink_cache_dir_fail_closed() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("create tempdir");
        let real_dir = dir.path().join("real");
        let link_dir = dir.path().join("link");
        std::fs::create_dir_all(&real_dir).expect("create real dir");
        symlink(&real_dir, &link_dir).expect("create symlink");

        let mut args = serve_args_loopback(8, None);
        args.cache_dir = Some(link_dir);
        let err = validate_serve_args(&args).expect_err("symlink --cache-dir must fail closed");
        assert!(err.to_string().contains("symlink"), "unexpected error: {err}");
    }
}
