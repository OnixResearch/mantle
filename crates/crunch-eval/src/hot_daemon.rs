//! Hot persistent incremental Nickel evaluation & shell memoization daemon.
//!
//! Provides two composable layers with zero `unsafe` code:
//!
//! 1. [`IncrementalEvalGraph`] — a bounded, BLAKE3-keyed Salsa/DICE-style in-memory incremental
//!    memo graph keyed by `(root_canonical_path, target_attr, input_closure_blake3)`. Each entry
//!    records its exact transitive imported `.ncl` files together with `(mtime_ns, len,
//!    content_blake3)` fingerprints. Warm hits re-verify only those tracked input fingerprints in
//!    O(files) with **0** Nickel parses or evaluations. Editing any single imported file
//!    invalidates only dependent entries via the reverse dependency index while keeping unrelated
//!    cached targets hot.
//! 2. [`HotEvalDaemon`] / [`HotEvalClient`] — a 1-RTT `AF_UNIX` framed binary RPC server and client
//!    enforcing socket-parent safety (rejecting symlink socket paths and symlink parents, setting
//!    `0600` permissions on bind), bounded frame sizes, and bounded read timeouts.
//!
//! Every verified evaluation returns a sealed, non-forgeable
//! [`VerifiedHotEvalReceipt`] witness constructible exclusively inside this
//! module.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;
use std::time::UNIX_EPOCH;

use nickel_lang_core::cache::normalize_path;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::EVALUATOR_ID;
use crate::EVALUATOR_VERSION;
use crate::EvalTarget;
use crate::IncrementalEvalCache;
use crate::eval_cache::EMBEDDED_NICKEL_VERSION;
use crate::evaluate_attr_to_canonical_json;
use crate::evaluate_to_canonical_json;
use crate::stdlib;
use crate::watch_imports;
use crate::watch_imports::SharedImportCache;

/// Canonical schema version stamped into every [`VerifiedHotEvalReceipt`].
pub const HOT_EVAL_SCHEMA_V1: &str = "mantle.hot-eval-receipt.v1";

/// 4-byte framed RPC magic header (`MHE1` = Mantle Hot Eval v1).
pub const HOT_EVAL_WIRE_MAGIC: [u8; 4] = *b"MHE1";

/// Default maximum number of cached entries retained in the LRU graph.
pub const DEFAULT_MAX_ENTRIES: usize = 512;

/// Default maximum aggregate cached payload bytes across all memoized entries (64 MiB).
pub const DEFAULT_MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;

/// Default maximum framed request payload size accepted by [`HotEvalDaemon`] (1 MiB).
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Default maximum framed response payload size accepted by [`HotEvalClient`] (16 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Default per-connection socket read/write timeout in milliseconds.
pub const DEFAULT_IO_TIMEOUT_MS: u64 = 5_000;

/// Maximum bytes read from a single tracked source file while fingerprinting (16 MiB).
pub const MAX_TRACKED_FILE_BYTES: u64 = 16_777_216;

/// Maximum cumulative bytes read across all tracked source files in one closure (128 MiB).
pub const MAX_TRACKED_TOTAL_BYTES: u64 = 134_217_728;

/// Maximum simultaneous client worker connections accepted by a daemon.
pub const MAX_CONCURRENT_CONNECTIONS: usize = 64;

/// Maximum parallel worker threads spawned for a single batch cold evaluation.
pub const MAX_PARALLEL_EVAL_WORKERS: usize = 16;

/// Maximum number of file paths accepted in a single [`HotRequest::EvalBatch`] request.
pub const MAX_BATCH_PATHS: usize = 1_024;

const CLOSURE_DOMAIN_V1: &[u8] = b"mantle.hot-eval-closure.v1\0";
const WIRE_HEADER_LEN: usize = 8;
const BLAKE3_HEX_LEN: usize = 64;
const IDLE_POLL_SLICE: Duration = Duration::from_millis(25);
const MAX_IMPORT_PATHS: usize = 128;
const MAX_TARGET_ATTR_LEN: usize = 512;
const MAX_SHELL_ENV_VARS: usize = 2_048;

/// Fail-closed error type for [`IncrementalEvalGraph`], [`HotEvalDaemon`], and [`HotEvalClient`].
#[derive(Debug, Error)]
pub enum HotDaemonError {
    /// Invalid daemon or cache configuration parameters.
    #[error("invalid hot-eval daemon configuration: {0}")]
    InvalidConfig(String),

    /// Malformed or rejected RPC request arguments.
    #[error("invalid hot-eval request: {0}")]
    InvalidRequest(String),

    /// Socket path or parent directory failed safety validation.
    #[error("rejected unix socket path: {0}")]
    UnsafeSocketPath(String),

    /// Framed message declared a payload larger than the configured ceiling.
    #[error("framed RPC message size {len} exceeds maximum bound {max_bytes}")]
    FrameTooLarge { len: usize, max_bytes: usize },

    /// Wire protocol, framing, integrity, or serialization violation.
    #[error("hot-eval RPC protocol error: {0}")]
    Protocol(String),

    /// Nickel evaluation, import resolution, or shell projection failure.
    #[error("Nickel evaluation error: {0}")]
    Eval(String),

    /// Underlying filesystem or socket I/O error.
    #[error("hot-eval I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Daemon has been shut down or mutex was poisoned.
    #[error("hot-eval daemon is unavailable: {0}")]
    Unavailable(String),
}

/// Bounded resource and protocol configuration for [`IncrementalEvalGraph`] and [`HotEvalDaemon`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotDaemonConfig {
    /// Maximum memoized entries before deterministic LRU eviction.
    pub max_entries: usize,
    /// Maximum total cached payload bytes before deterministic LRU eviction.
    pub max_cached_bytes: usize,
    /// Maximum inbound RPC frame payload bytes before fail-closed rejection.
    pub max_request_bytes: usize,
    /// Maximum outbound/client RPC frame payload bytes.
    pub max_response_bytes: usize,
    /// Bounded socket read/write timeout.
    pub io_timeout: Duration,
}

impl Default for HotDaemonConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_cached_bytes: DEFAULT_MAX_CACHED_BYTES,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            io_timeout: Duration::from_millis(DEFAULT_IO_TIMEOUT_MS),
        }
    }
}

impl HotDaemonConfig {
    /// Validate that all capacity, frame, and timeout bounds are strictly positive.
    pub fn validate(&self) -> Result<(), HotDaemonError> {
        if self.max_entries == 0 {
            return Err(HotDaemonError::InvalidConfig("max_entries must be >= 1".to_string()));
        }
        if self.max_cached_bytes == 0 {
            return Err(HotDaemonError::InvalidConfig("max_cached_bytes must be >= 1".to_string()));
        }
        if self.max_request_bytes == 0 {
            return Err(HotDaemonError::InvalidConfig("max_request_bytes must be >= 1".to_string()));
        }
        if self.max_response_bytes == 0 {
            return Err(HotDaemonError::InvalidConfig("max_response_bytes must be >= 1".to_string()));
        }
        if self.io_timeout.is_zero() {
            return Err(HotDaemonError::InvalidConfig("io_timeout must be non-zero".to_string()));
        }
        Ok(())
    }
}

/// Whether an evaluation was served directly from verified memoized state or freshly evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheOutcome {
    /// All tracked input fingerprints matched; served with 0 Nickel evaluations.
    Hit,
    /// Cold entry or invalidated dependency; freshly evaluated by Nickel.
    Miss,
}

/// Exact on-disk fingerprint tracked for a single transitive `.ncl` dependency.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackedFileFingerprint {
    /// Canonical filesystem path of the tracked input file.
    pub canonical_path: PathBuf,
    /// Modification timestamp in nanoseconds since `UNIX_EPOCH`.
    pub mtime_ns: u64,
    /// Exact byte length of the tracked file.
    pub len: u64,
    /// Lowercase 64-character hex BLAKE3 digest of the file contents.
    pub content_blake3: String,
}

/// Canonical cache key identifying an evaluated target and its full input closure.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalGraphKey {
    /// Canonical filesystem path of the root `.ncl` file.
    pub root_canonical_path: PathBuf,
    /// Optional dot-separated target attribute path (`None` = full document).
    pub target_attr: Option<String>,
    /// Domain-separated 64-hex BLAKE3 digest over evaluator, stdlib, target, and all tracked
    /// inputs.
    pub input_closure_blake3: String,
}

/// Deterministic shell environment export derived from an evaluated Nickel record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShellExportPayload {
    /// Canonical JSON representation of the evaluated shell target.
    pub canonical_json: String,
    /// Deterministically sorted environment variable bindings (`KEY -> VALUE`).
    pub env: BTreeMap<String, String>,
    /// Ordered store/tool bin directories to prepend to `PATH`.
    pub path_prepend: Vec<String>,
    /// Optional shell hook snippet declared by the target.
    pub shell_hook: Option<String>,
    /// Deterministic POSIX-safe `export` script rendered from `env` and `path_prepend`.
    pub export_script: String,
}

/// Runtime telemetry reported by [`IncrementalEvalGraph::stats`] and [`HotRequest::Stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalGraphStats {
    /// Number of live memoized entries currently held in memory.
    pub entries: usize,
    /// Approximate aggregate payload bytes currently held in memory.
    pub cached_bytes: usize,
    /// Total verified cache hits (served with 0 Nickel evals).
    pub hits: u64,
    /// Total cache misses that triggered Nickel evaluation.
    pub misses: u64,
    /// Total underlying Nickel evaluations executed by this graph.
    pub nickel_evals: u64,
    /// Total entries removed via dependency change detection or explicit invalidation.
    pub invalidations: u64,
    /// Total entries evicted by bounded deterministic LRU capacity enforcement.
    pub evictions: u64,
    /// Total malformed, oversized, or invalid RPC requests rejected fail-closed.
    pub rejected_requests: u64,
}

/// Sealed, non-forgeable witness proving an evaluation receipt was minted either
/// by [`IncrementalEvalGraph`] after fingerprint verification / Nickel evaluation,
/// or by [`HotEvalClient`] after verifying wire schema, closure hash, and
/// BLAKE3 payload integrity.
///
/// External callers cannot struct-construct, clone, copy, default-construct, or
/// deserialize this witness.
///
/// ```compile_fail
/// use std::path::PathBuf;
/// use crunch_eval::hot_daemon::{CacheOutcome, EvalGraphKey, VerifiedHotEvalReceipt};
///
/// let _forged = VerifiedHotEvalReceipt {
///     schema: "mantle.hot-eval-receipt.v1".to_string(),
///     key: EvalGraphKey {
///         root_canonical_path: PathBuf::from("/tmp/forged.ncl"),
///         target_attr: None,
///         input_closure_blake3: "0".repeat(64),
///     },
///     outcome: CacheOutcome::Hit,
///     canonical_json: "{}".to_string(),
///     output_blake3: "0".repeat(64),
///     tracked_inputs: Vec::new(),
///     shell_export: None,
///     eval_elapsed_us: 0,
///     _seal: (),
/// };
/// ```
///
/// ```compile_fail
/// use crunch_eval::hot_daemon::VerifiedHotEvalReceipt;
///
/// fn assert_clone<T: Clone>() {}
/// assert_clone::<VerifiedHotEvalReceipt>();
/// ```
///
/// ```compile_fail
/// use crunch_eval::hot_daemon::VerifiedHotEvalReceipt;
///
/// fn assert_copy<T: Copy>() {}
/// assert_copy::<VerifiedHotEvalReceipt>();
/// ```
///
/// ```compile_fail
/// use crunch_eval::hot_daemon::VerifiedHotEvalReceipt;
///
/// fn assert_default<T: Default>() {}
/// assert_default::<VerifiedHotEvalReceipt>();
/// ```
///
/// ```compile_fail
/// use crunch_eval::hot_daemon::VerifiedHotEvalReceipt;
/// use serde::Deserialize;
///
/// fn assert_deserialize<'de, T: Deserialize<'de>>() {}
/// assert_deserialize::<VerifiedHotEvalReceipt>();
/// ```
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct VerifiedHotEvalReceipt {
    schema: String,
    key: EvalGraphKey,
    outcome: CacheOutcome,
    canonical_json: String,
    output_blake3: String,
    tracked_inputs: Vec<TrackedFileFingerprint>,
    shell_export: Option<ShellExportPayload>,
    eval_elapsed_us: u64,
    #[serde(skip)]
    _seal: (),
}

impl VerifiedHotEvalReceipt {
    /// Canonical receipt schema identifier (`"mantle.hot-eval-receipt.v1"`).
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Canonical `(root_canonical_path, target_attr, input_closure_blake3)` evaluation key.
    pub fn key(&self) -> &EvalGraphKey {
        &self.key
    }

    /// Whether this receipt was satisfied by a verified cache hit or a fresh Nickel evaluation.
    pub const fn outcome(&self) -> CacheOutcome {
        self.outcome
    }

    /// Canonical JSON output produced for the evaluated target.
    pub fn canonical_json(&self) -> &str {
        &self.canonical_json
    }

    /// Lowercase 64-hex BLAKE3 digest of `canonical_json`.
    pub fn output_blake3(&self) -> &str {
        &self.output_blake3
    }

    /// Sorted list of transitive tracked input files and their verified fingerprints.
    pub fn tracked_inputs(&self) -> &[TrackedFileFingerprint] {
        &self.tracked_inputs
    }

    /// Shell export payload when produced by a `ShellExport` request.
    pub fn shell_export(&self) -> Option<&ShellExportPayload> {
        self.shell_export.as_ref()
    }

    /// Server-side evaluation or verification elapsed time in microseconds.
    pub const fn eval_elapsed_us(&self) -> u64 {
        self.eval_elapsed_us
    }
}

/// Typed framed RPC request accepted by [`HotEvalDaemon`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum HotRequest {
    /// Evaluate a `.ncl` file (or a dot-separated `target_attr`) to canonical JSON.
    EvalFile {
        path: PathBuf,
        target_attr: Option<String>,
        import_paths: Vec<PathBuf>,
    },
    /// Evaluate a batch of `.ncl` files concurrently across bounded worker threads and
    /// admit memo entries in deterministic lexical order.
    EvalBatch { paths: Vec<PathBuf> },
    /// Evaluate a `.ncl` shell target and project deterministic environment exports.
    ShellExport {
        path: PathBuf,
        target_attr: Option<String>,
        import_paths: Vec<PathBuf>,
    },
    /// Explicitly invalidate all cached entries depending on `path`.
    InvalidatePath { path: PathBuf },
    /// Return current memo graph counters and cache occupancy.
    Stats,
    /// Gracefully stop the daemon accept loop and unlink the bound socket.
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvalResponseWire {
    schema: String,
    key: EvalGraphKey,
    outcome: CacheOutcome,
    canonical_json: String,
    output_blake3: String,
    tracked_inputs: Vec<TrackedFileFingerprint>,
    shell_export: Option<ShellExportPayload>,
    eval_elapsed_us: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum HotResponse {
    EvalOk(Box<EvalResponseWire>),
    BatchEvaluated {
        receipts: Vec<EvalResponseWire>,
        worker_threads: usize,
        elapsed_us: u64,
    },
    Invalidated {
        evicted_entries: usize,
    },
    Stats(EvalGraphStats),
    ShutdownAck,
    Error {
        code: String,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum QueryKind {
    EvalFile,
    ShellExport,
}

impl QueryKind {
    const fn domain_tag(self) -> &'static [u8] {
        match self {
            Self::EvalFile => b"eval-file",
            Self::ShellExport => b"shell-export",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct LogicalQuery {
    root_canonical_path: PathBuf,
    target_attr: Option<String>,
    import_paths: Vec<PathBuf>,
    kind: QueryKind,
}

#[derive(Clone)]
struct MemoEntry {
    key: EvalGraphKey,
    canonical_json: String,
    output_blake3: String,
    shell_export: Option<ShellExportPayload>,
    tracked_inputs: Vec<TrackedFileFingerprint>,
    approx_bytes: usize,
    last_used_seq: u64,
}

struct EvaluatedColdEntry {
    entry: MemoEntry,
    snapshot_stable: bool,
    elapsed_us: u64,
}

/// Pure bounded Salsa/DICE-style incremental Nickel memoization graph.
///
/// Tracks exact transitive `.ncl` dependencies with `(mtime_ns, len, content_blake3)`
/// fingerprints, verifies hits in O(tracked files) without invoking Nickel, and
/// invalidates only dependent entries on single-file edits.
pub struct IncrementalEvalGraph {
    config: HotDaemonConfig,
    entries: BTreeMap<LogicalQuery, MemoEntry>,
    lru_index: BTreeMap<(u64, LogicalQuery), ()>,
    dependents_by_file: BTreeMap<PathBuf, BTreeSet<LogicalQuery>>,
    cached_bytes: usize,
    access_clock: u64,
    stats: EvalGraphStats,
    disk_cache: Option<IncrementalEvalCache>,
}

impl Default for IncrementalEvalGraph {
    fn default() -> Self {
        Self::with_config(HotDaemonConfig::default()).expect("default HotDaemonConfig must be valid")
    }
}

impl IncrementalEvalGraph {
    /// Create an [`IncrementalEvalGraph`] with explicit bounded capacity limits.
    pub fn with_config(config: HotDaemonConfig) -> Result<Self, HotDaemonError> {
        config.validate()?;
        Ok(Self {
            config,
            entries: BTreeMap::new(),
            lru_index: BTreeMap::new(),
            dependents_by_file: BTreeMap::new(),
            cached_bytes: 0,
            access_clock: 0,
            stats: EvalGraphStats::default(),
            disk_cache: None,
        })
    }

    /// Create an [`IncrementalEvalGraph`] backed by a persistent L2 disk dependency-graph
    /// cache directory so daemon restarts hit verified cache entries with 0 Nickel evals.
    pub fn with_config_and_disk_cache(
        config: HotDaemonConfig,
        disk_cache_dir: impl Into<PathBuf>,
    ) -> Result<Self, HotDaemonError> {
        let dir = disk_cache_dir.into();
        if dir.as_os_str().is_empty() {
            return Err(HotDaemonError::InvalidConfig("disk_cache_dir must not be empty".to_string()));
        }
        if let Ok(meta) = fs::symlink_metadata(&dir)
            && meta.file_type().is_symlink()
        {
            return Err(HotDaemonError::InvalidConfig(format!(
                "disk_cache_dir '{}' must not be a symlink",
                dir.display()
            )));
        }
        let mut graph = Self::with_config(config)?;
        graph.disk_cache = Some(IncrementalEvalCache::with_disk_dir(dir));
        Ok(graph)
    }

    /// Return current cache occupancy and evaluation counters.
    pub fn stats(&self) -> EvalGraphStats {
        EvalGraphStats {
            entries: self.entries.len(),
            cached_bytes: self.cached_bytes,
            ..self.stats
        }
    }

    /// Return the configured bounds for this memo graph.
    pub fn config(&self) -> &HotDaemonConfig {
        &self.config
    }

    /// Evaluate `root_path` (optionally projecting dot-separated `target_attr`) to canonical JSON.
    pub fn eval_file(
        &mut self,
        root_path: &Path,
        target_attr: Option<&str>,
        import_paths: &[PathBuf],
    ) -> Result<VerifiedHotEvalReceipt, HotDaemonError> {
        self.eval_query(root_path, target_attr, import_paths, QueryKind::EvalFile)
    }

    /// Evaluate multiple `.ncl` root files concurrently using a bounded `std::thread::scope`
    /// worker pool (`available_parallelism().min(16)`), then merge newly evaluated memo
    /// entries into the graph in deterministic lexical canonical-path order.
    ///
    /// Already-warm entries are verified in O(tracked files) without invoking Nickel.
    /// Returned receipts correspond 1-to-1 with `paths` in caller order.
    pub fn eval_files_parallel(
        &mut self,
        paths: &[PathBuf],
        import_paths: &[PathBuf],
    ) -> Result<Vec<VerifiedHotEvalReceipt>, HotDaemonError> {
        let (receipts, _workers) = self.eval_files_parallel_with_workers(paths, import_paths)?;
        Ok(receipts)
    }

    /// Evaluate `root_path` (optionally projecting dot-separated `target_attr`) and build
    /// a deterministic [`ShellExportPayload`] attached to the returned witness.
    pub fn shell_export(
        &mut self,
        root_path: &Path,
        target_attr: Option<&str>,
        import_paths: &[PathBuf],
    ) -> Result<VerifiedHotEvalReceipt, HotDaemonError> {
        self.eval_query(root_path, target_attr, import_paths, QueryKind::ShellExport)
    }

    /// Invalidate all memoized entries that transitively depend on `path`.
    ///
    /// Leaves unrelated cached entries hot and returns the number of evicted entries.
    pub fn invalidate_path(&mut self, path: &Path) -> usize {
        if path.as_os_str().is_empty() {
            return 0;
        }
        let mut candidates = BTreeSet::new();
        if let Ok(canonical) = fs::canonicalize(path) {
            candidates.insert(canonical);
        }
        if let Ok(normalized) = normalize_path(path) {
            candidates.insert(normalized);
        }
        candidates.insert(path.to_path_buf());

        let mut removed = 0_usize;
        for candidate in candidates {
            removed = removed.saturating_add(self.invalidate_canonical_path(&candidate));
        }
        removed
    }

    fn record_rejected_request(&mut self) {
        self.stats.rejected_requests = self.stats.rejected_requests.saturating_add(1);
    }

    fn eval_query(
        &mut self,
        root_path: &Path,
        target_attr: Option<&str>,
        import_paths: &[PathBuf],
        kind: QueryKind,
    ) -> Result<VerifiedHotEvalReceipt, HotDaemonError> {
        let start = Instant::now();
        validate_query_inputs(root_path, target_attr, import_paths)?;

        let canonical_root = canonicalize_regular_file(root_path)?;
        let normalized_imports = normalize_import_paths(import_paths)?;
        let logical_query = LogicalQuery {
            root_canonical_path: canonical_root,
            target_attr: target_attr.map(str::to_owned),
            import_paths: normalized_imports.clone(),
            kind,
        };

        // Fast warm-hit path: re-verify ONLY tracked input fingerprints in O(files)
        // with zero Nickel parsing or evaluation.
        if let Some(existing) = self.entries.get(&logical_query) {
            let changed_files = verify_tracked_inputs(&existing.tracked_inputs);
            if changed_files.is_empty() {
                self.touch_entry(&logical_query);
                self.stats.hits = self.stats.hits.saturating_add(1);
                let hit_entry = self
                    .entries
                    .get(&logical_query)
                    .ok_or_else(|| HotDaemonError::Unavailable("memo entry vanished during hit".to_string()))?;
                return Ok(receipt_from_entry(hit_entry, CacheOutcome::Hit, elapsed_micros(start)));
            }

            // Invalidate only entries depending on the exact changed files.
            for changed in changed_files {
                let _ = self.invalidate_canonical_path(&changed);
            }
            if self.remove_entry(&logical_query) {
                self.stats.invalidations = self.stats.invalidations.saturating_add(1);
            }
        }

        // Cold / invalidated path: first consult optional persistent L2 disk dependency-graph
        // cache so restarted daemons hit verified entries with 0 Nickel parses/evaluations.
        let os_imports: Vec<OsString> = normalized_imports.iter().map(|p| p.as_os_str().to_owned()).collect();
        if let Some(hydrated) = self.try_hydrate_from_disk(&logical_query, &os_imports, None) {
            self.stats.hits = self.stats.hits.saturating_add(1);
            let receipt = receipt_from_entry(&hydrated, CacheOutcome::Hit, elapsed_micros(start));
            if hydrated.approx_bytes <= self.config.max_cached_bytes {
                self.insert_entry(logical_query, hydrated);
            }
            return Ok(receipt);
        }

        // True cold miss: discover exact transitive imports, fingerprint them,
        // evaluate Nickel, verify snapshot stability, and admit into L1 LRU + L2 disk cache.
        let evaluated = evaluate_cold_query(&logical_query, &os_imports, None)?;
        self.admit_cold_entry(logical_query, &evaluated, &os_imports, None);
        Ok(receipt_from_entry(&evaluated.entry, CacheOutcome::Miss, elapsed_micros(start)))
    }

    fn eval_files_parallel_with_workers(
        &mut self,
        paths: &[PathBuf],
        import_paths: &[PathBuf],
    ) -> Result<(Vec<VerifiedHotEvalReceipt>, usize), HotDaemonError> {
        if paths.len() > MAX_BATCH_PATHS {
            return Err(HotDaemonError::InvalidRequest(format!(
                "eval_batch paths length {} exceeds ceiling {MAX_BATCH_PATHS}",
                paths.len()
            )));
        }
        validate_import_paths(import_paths)?;
        if paths.is_empty() {
            return Ok((Vec::new(), 0));
        }

        let normalized_imports = normalize_import_paths(import_paths)?;
        let os_imports: Vec<OsString> = normalized_imports.iter().map(|p| p.as_os_str().to_owned()).collect();
        let shared_imports = SharedImportCache::new();

        // Phase 1: Validate & canonicalize every requested path, preserving caller order while
        // deduplicating unique targets in deterministic lexical (BTreeSet) order.
        let mut requested_queries = Vec::with_capacity(paths.len());
        let mut unique_queries: BTreeSet<LogicalQuery> = BTreeSet::new();
        for path in paths {
            validate_query_inputs(path, None, &[])?;
            let canonical_root = canonicalize_regular_file(path)?;
            let logical_query = LogicalQuery {
                root_canonical_path: canonical_root,
                target_attr: None,
                import_paths: normalized_imports.clone(),
                kind: QueryKind::EvalFile,
            };
            unique_queries.insert(logical_query.clone());
            requested_queries.push(logical_query);
        }

        // Phase 2: Partition unique queries (in lexical order) into verified warm hits (L1 memory
        // or L2 persistent disk dep-graph cache) vs cold/invalidated misses.
        let mut warm_snapshots: BTreeMap<LogicalQuery, (MemoEntry, u64, bool)> = BTreeMap::new();
        let mut cold_queries: Vec<LogicalQuery> = Vec::new();
        for query in &unique_queries {
            if let Some(existing) = self.entries.get(query) {
                let verify_start = Instant::now();
                let changed_files = verify_tracked_inputs(&existing.tracked_inputs);
                if changed_files.is_empty() {
                    warm_snapshots.insert(query.clone(), (existing.clone(), elapsed_micros(verify_start), false));
                    continue;
                }
                for changed in changed_files {
                    let _ = self.invalidate_canonical_path(&changed);
                }
                if self.remove_entry(query) {
                    self.stats.invalidations = self.stats.invalidations.saturating_add(1);
                }
            }
            let disk_start = Instant::now();
            if let Some(hydrated) = self.try_hydrate_from_disk(query, &os_imports, Some(&shared_imports)) {
                warm_snapshots.insert(query.clone(), (hydrated, elapsed_micros(disk_start), true));
                continue;
            }
            cold_queries.push(query.clone());
        }

        // Phase 3: Evaluate cold misses concurrently across bounded std::thread::scope workers
        // sharing ONE SharedImportCache so shared imports are parsed and hashed only once.
        let worker_count = parallel_worker_count(cold_queries.len());
        let cold_outcomes = evaluate_cold_queries_parallel(&cold_queries, &os_imports, worker_count, &shared_imports)?;
        let fresh_by_query: BTreeMap<LogicalQuery, EvaluatedColdEntry> =
            cold_queries.into_iter().zip(cold_outcomes).collect();

        // Phase 4: Merge hits and cold admissions into the memo graph in 100% deterministic
        // lexical order, guaranteeing identical LRU/eviction state vs sequential lexical eval.
        for query in &unique_queries {
            if let Some(evaluated) = fresh_by_query.get(query) {
                self.admit_cold_entry(query.clone(), evaluated, &os_imports, Some(&shared_imports));
            } else if let Some((entry, _, from_disk)) = warm_snapshots.get(query) {
                if *from_disk && entry.approx_bytes <= self.config.max_cached_bytes {
                    self.insert_entry(query.clone(), entry.clone());
                } else {
                    self.touch_entry(query);
                }
                self.stats.hits = self.stats.hits.saturating_add(1);
            }
        }

        // Phase 5: Assemble verified receipts in caller input order, accounting for any
        // duplicate paths in the same batch as cache hits.
        let mut emitted_unique: BTreeSet<LogicalQuery> = BTreeSet::new();
        let mut receipts = Vec::with_capacity(requested_queries.len());
        for query in requested_queries {
            let first_occurrence = emitted_unique.insert(query.clone());
            if let Some(evaluated) = fresh_by_query.get(&query) {
                if first_occurrence {
                    receipts.push(receipt_from_entry(&evaluated.entry, CacheOutcome::Miss, evaluated.elapsed_us));
                } else {
                    let dup_start = Instant::now();
                    self.touch_entry(&query);
                    self.stats.hits = self.stats.hits.saturating_add(1);
                    receipts.push(receipt_from_entry(&evaluated.entry, CacheOutcome::Hit, elapsed_micros(dup_start)));
                }
            } else if let Some((entry, verify_us, _)) = warm_snapshots.get(&query) {
                if first_occurrence {
                    receipts.push(receipt_from_entry(entry, CacheOutcome::Hit, *verify_us));
                } else {
                    let dup_start = Instant::now();
                    self.touch_entry(&query);
                    self.stats.hits = self.stats.hits.saturating_add(1);
                    receipts.push(receipt_from_entry(entry, CacheOutcome::Hit, elapsed_micros(dup_start)));
                }
            } else {
                return Err(HotDaemonError::Unavailable("missing batch evaluation outcome".to_string()));
            }
        }

        Ok((receipts, worker_count))
    }

    fn try_hydrate_from_disk(
        &self,
        logical_query: &LogicalQuery,
        os_imports: &[OsString],
        shared: Option<&SharedImportCache>,
    ) -> Option<MemoEntry> {
        let disk = self.disk_cache.as_ref()?;
        let eval_target = eval_target_for_query(logical_query);
        let (canonical_json, _cache_key, tracked_paths) =
            disk.try_fast_depgraph_disk_hit(&logical_query.root_canonical_path, os_imports, &eval_target, shared)?;
        let tracked_inputs = fingerprint_closure(&tracked_paths).ok()?;
        let input_closure_blake3 = compute_input_closure_blake3(
            &logical_query.root_canonical_path,
            logical_query.target_attr.as_deref(),
            &logical_query.import_paths,
            logical_query.kind,
            &tracked_inputs,
        )
        .ok()?;
        let shell_export = match logical_query.kind {
            QueryKind::EvalFile => None,
            QueryKind::ShellExport => Some(extract_shell_export(&canonical_json).ok()?),
        };
        let output_blake3 = blake3::hash(canonical_json.as_bytes()).to_hex().to_string();
        let key = EvalGraphKey {
            root_canonical_path: logical_query.root_canonical_path.clone(),
            target_attr: logical_query.target_attr.clone(),
            input_closure_blake3,
        };
        let approx_bytes = estimate_entry_bytes(&key, &canonical_json, &tracked_inputs, shell_export.as_ref());
        Some(MemoEntry {
            key,
            canonical_json,
            output_blake3,
            shell_export,
            tracked_inputs,
            approx_bytes,
            last_used_seq: 0,
        })
    }

    fn admit_cold_entry(
        &mut self,
        logical_query: LogicalQuery,
        evaluated: &EvaluatedColdEntry,
        os_imports: &[OsString],
        shared: Option<&SharedImportCache>,
    ) {
        self.stats.misses = self.stats.misses.saturating_add(1);
        self.stats.nickel_evals = self.stats.nickel_evals.saturating_add(1);

        if evaluated.snapshot_stable {
            if let Some(disk) = &self.disk_cache {
                let eval_target = eval_target_for_query(&logical_query);
                disk.persist_depgraph_snapshot(
                    &logical_query.root_canonical_path,
                    os_imports,
                    &eval_target,
                    &evaluated.entry.canonical_json,
                    shared,
                );
            }
            if evaluated.entry.approx_bytes <= self.config.max_cached_bytes {
                self.insert_entry(logical_query, evaluated.entry.clone());
            }
        }
    }

    fn invalidate_canonical_path(&mut self, canonical_path: &Path) -> usize {
        let Some(dependents) = self.dependents_by_file.remove(canonical_path) else {
            return 0;
        };
        let mut removed = 0_usize;
        for dep_query in dependents {
            if self.remove_entry(&dep_query) {
                removed = removed.saturating_add(1);
            }
        }
        self.stats.invalidations = self.stats.invalidations.saturating_add(u64::try_from(removed).unwrap_or(u64::MAX));
        removed
    }

    fn touch_entry(&mut self, query: &LogicalQuery) {
        self.access_clock = self.access_clock.saturating_add(1);
        let new_seq = self.access_clock;
        if let Some(entry) = self.entries.get_mut(query) {
            let old_seq = entry.last_used_seq;
            self.lru_index.remove(&(old_seq, query.clone()));
            entry.last_used_seq = new_seq;
            self.lru_index.insert((new_seq, query.clone()), ());
        }
    }

    fn insert_entry(&mut self, query: LogicalQuery, mut entry: MemoEntry) {
        let _ = self.remove_entry(&query);

        while self.entries.len() >= self.config.max_entries
            || self.cached_bytes.saturating_add(entry.approx_bytes) > self.config.max_cached_bytes
        {
            let Some((_, oldest_query)) = self.lru_index.keys().next().cloned() else {
                break;
            };
            if self.remove_entry(&oldest_query) {
                self.stats.evictions = self.stats.evictions.saturating_add(1);
            } else {
                break;
            }
        }

        self.access_clock = self.access_clock.saturating_add(1);
        entry.last_used_seq = self.access_clock;
        let entry_bytes = entry.approx_bytes;
        let seq = entry.last_used_seq;

        for fp in &entry.tracked_inputs {
            self.dependents_by_file.entry(fp.canonical_path.clone()).or_default().insert(query.clone());
        }
        self.lru_index.insert((seq, query.clone()), ());
        self.cached_bytes = self.cached_bytes.saturating_add(entry_bytes);
        self.entries.insert(query, entry);

        debug_assert!(self.entries.len() <= self.config.max_entries);
        debug_assert!(self.cached_bytes <= self.config.max_cached_bytes);
    }

    fn remove_entry(&mut self, query: &LogicalQuery) -> bool {
        let Some(entry) = self.entries.remove(query) else {
            return false;
        };
        self.lru_index.remove(&(entry.last_used_seq, query.clone()));
        self.cached_bytes = self.cached_bytes.saturating_sub(entry.approx_bytes);
        for fp in &entry.tracked_inputs {
            let should_prune = match self.dependents_by_file.get_mut(&fp.canonical_path) {
                Some(set) => {
                    set.remove(query);
                    set.is_empty()
                }
                None => false,
            };
            if should_prune {
                self.dependents_by_file.remove(&fp.canonical_path);
            }
        }
        true
    }
}

struct BoundUnixSocket {
    listener: UnixListener,
    path: PathBuf,
    dev_ino: (u64, u64),
}

impl Drop for BoundUnixSocket {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && meta.file_type().is_socket()
            && (meta.dev(), meta.ino()) == self.dev_ino
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// 1-RTT `AF_UNIX` framed RPC server backed by a persistent [`IncrementalEvalGraph`].
pub struct HotEvalDaemon {
    socket_path: PathBuf,
    shutdown_flag: Arc<AtomicBool>,
    graph: Arc<Mutex<IncrementalEvalGraph>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl HotEvalDaemon {
    /// Validate socket parent safety, bind `socket_path` with `0600` permissions,
    /// and start serving 1-RTT framed requests in a background accept loop.
    pub fn bind(socket_path: impl AsRef<Path>, config: HotDaemonConfig) -> Result<Self, HotDaemonError> {
        let graph = IncrementalEvalGraph::with_config(config.clone())?;
        Self::bind_with_graph(socket_path, config, graph)
    }

    /// Like [`Self::bind`], backed by a persistent L2 disk dependency-graph cache
    /// directory so daemon restarts immediately serve verified hits with 0 Nickel evals.
    pub fn bind_with_disk_cache(
        socket_path: impl AsRef<Path>,
        config: HotDaemonConfig,
        disk_cache_dir: impl Into<PathBuf>,
    ) -> Result<Self, HotDaemonError> {
        let graph = IncrementalEvalGraph::with_config_and_disk_cache(config.clone(), disk_cache_dir)?;
        Self::bind_with_graph(socket_path, config, graph)
    }

    fn bind_with_graph(
        socket_path: impl AsRef<Path>,
        config: HotDaemonConfig,
        graph: IncrementalEvalGraph,
    ) -> Result<Self, HotDaemonError> {
        config.validate()?;
        let socket_path = socket_path.as_ref().to_path_buf();
        let bound = bind_safe_unix_socket(&socket_path)?;

        let graph = Arc::new(Mutex::new(graph));
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let active_conns = Arc::new(AtomicUsize::new(0));

        let accept_graph = Arc::clone(&graph);
        let accept_shutdown = Arc::clone(&shutdown_flag);
        let accept_conns = Arc::clone(&active_conns);

        let accept_thread = thread::Builder::new().name("mantle-hot-eval-daemon".to_string()).spawn(move || {
            run_accept_loop(bound, config, accept_graph, accept_shutdown, accept_conns);
        })?;

        Ok(Self {
            socket_path,
            shutdown_flag,
            graph,
            accept_thread: Some(accept_thread),
        })
    }

    /// Return the bound `AF_UNIX` socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Inspect live memo graph statistics directly from the daemon.
    pub fn stats(&self) -> Result<EvalGraphStats, HotDaemonError> {
        let guard = self
            .graph
            .lock()
            .map_err(|_| HotDaemonError::Unavailable("daemon graph mutex poisoned".to_string()))?;
        Ok(guard.stats())
    }

    /// Signal graceful shutdown, wake the accept loop, and wait for cleanup.
    pub fn shutdown(&mut self) -> Result<(), HotDaemonError> {
        self.shutdown_flag.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(handle) = self.accept_thread.take() {
            handle
                .join()
                .map_err(|_| HotDaemonError::Unavailable("daemon accept thread panicked".to_string()))?;
        }
        Ok(())
    }
}

impl Drop for HotEvalDaemon {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// Persistent 1-RTT `AF_UNIX` framed RPC client for [`HotEvalDaemon`].
pub struct HotEvalClient {
    stream: UnixStream,
    max_request_bytes: usize,
    max_response_bytes: usize,
}

impl HotEvalClient {
    /// Connect to a running [`HotEvalDaemon`] using default bounds after verifying
    /// socket path safety (rejects symlinks and non-sockets).
    pub fn connect(socket_path: impl AsRef<Path>) -> Result<Self, HotDaemonError> {
        Self::connect_with_config(socket_path, &HotDaemonConfig::default())
    }

    /// Connect to a running [`HotEvalDaemon`] with explicit frame and timeout bounds.
    pub fn connect_with_config(
        socket_path: impl AsRef<Path>,
        config: &HotDaemonConfig,
    ) -> Result<Self, HotDaemonError> {
        config.validate()?;
        let path = socket_path.as_ref();
        validate_client_socket_path(path)?;

        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(config.io_timeout))?;
        stream.set_write_timeout(Some(config.io_timeout))?;
        Ok(Self {
            stream,
            max_request_bytes: config.max_request_bytes,
            max_response_bytes: config.max_response_bytes,
        })
    }

    /// Request a cached or fresh Nickel evaluation over 1-RTT framed RPC.
    pub fn eval_file(
        &mut self,
        path: &Path,
        target_attr: Option<&str>,
        import_paths: &[PathBuf],
    ) -> Result<VerifiedHotEvalReceipt, HotDaemonError> {
        let req = HotRequest::EvalFile {
            path: path.to_path_buf(),
            target_attr: target_attr.map(str::to_owned),
            import_paths: import_paths.to_vec(),
        };
        match self.round_trip(&req)? {
            HotResponse::EvalOk(wire) => verify_wire_receipt(*wire, false),
            HotResponse::Error { code, message } => Err(map_remote_error(&code, message)),
            other => Err(HotDaemonError::Protocol(format!("unexpected response to eval_file: {other:?}"))),
        }
    }

    /// Request parallel multi-core evaluation of a batch of `.ncl` files over 1-RTT framed RPC.
    ///
    /// Every returned [`VerifiedHotEvalReceipt`] is verified locally for schema, closure digest,
    /// tracked input digests, and BLAKE3 payload integrity before being minted.
    pub fn eval_batch(&mut self, paths: &[PathBuf]) -> Result<Vec<VerifiedHotEvalReceipt>, HotDaemonError> {
        let req = HotRequest::EvalBatch { paths: paths.to_vec() };
        match self.round_trip(&req)? {
            HotResponse::BatchEvaluated { receipts, .. } => {
                if receipts.len() != paths.len() {
                    return Err(HotDaemonError::Protocol(format!(
                        "eval_batch response returned {} receipts for {} requested paths",
                        receipts.len(),
                        paths.len()
                    )));
                }
                let mut verified = Vec::with_capacity(receipts.len());
                for wire in receipts {
                    verified.push(verify_wire_receipt(wire, false)?);
                }
                Ok(verified)
            }
            HotResponse::Error { code, message } => Err(map_remote_error(&code, message)),
            other => Err(HotDaemonError::Protocol(format!("unexpected response to eval_batch: {other:?}"))),
        }
    }

    /// Request a cached or fresh Nickel shell environment export over 1-RTT framed RPC.
    pub fn shell_export(
        &mut self,
        path: &Path,
        target_attr: Option<&str>,
        import_paths: &[PathBuf],
    ) -> Result<VerifiedHotEvalReceipt, HotDaemonError> {
        let req = HotRequest::ShellExport {
            path: path.to_path_buf(),
            target_attr: target_attr.map(str::to_owned),
            import_paths: import_paths.to_vec(),
        };
        match self.round_trip(&req)? {
            HotResponse::EvalOk(wire) => verify_wire_receipt(*wire, true),
            HotResponse::Error { code, message } => Err(map_remote_error(&code, message)),
            other => Err(HotDaemonError::Protocol(format!("unexpected response to shell_export: {other:?}"))),
        }
    }

    /// Explicitly invalidate all daemon cache entries depending on `path`.
    pub fn invalidate_path(&mut self, path: &Path) -> Result<usize, HotDaemonError> {
        let req = HotRequest::InvalidatePath {
            path: path.to_path_buf(),
        };
        match self.round_trip(&req)? {
            HotResponse::Invalidated { evicted_entries } => Ok(evicted_entries),
            HotResponse::Error { code, message } => Err(map_remote_error(&code, message)),
            other => Err(HotDaemonError::Protocol(format!("unexpected response to invalidate_path: {other:?}"))),
        }
    }

    /// Fetch current memo graph statistics from the daemon.
    pub fn stats(&mut self) -> Result<EvalGraphStats, HotDaemonError> {
        match self.round_trip(&HotRequest::Stats)? {
            HotResponse::Stats(stats) => Ok(stats),
            HotResponse::Error { code, message } => Err(map_remote_error(&code, message)),
            other => Err(HotDaemonError::Protocol(format!("unexpected response to stats: {other:?}"))),
        }
    }

    /// Request graceful daemon shutdown.
    pub fn shutdown(&mut self) -> Result<(), HotDaemonError> {
        match self.round_trip(&HotRequest::Shutdown)? {
            HotResponse::ShutdownAck => Ok(()),
            HotResponse::Error { code, message } => Err(map_remote_error(&code, message)),
            other => Err(HotDaemonError::Protocol(format!("unexpected response to shutdown: {other:?}"))),
        }
    }

    fn round_trip(&mut self, request: &HotRequest) -> Result<HotResponse, HotDaemonError> {
        write_framed_json(&mut self.stream, request, self.max_request_bytes)?;
        read_framed_json(&mut self.stream, self.max_response_bytes)
    }
}

fn run_accept_loop(
    bound: BoundUnixSocket,
    config: HotDaemonConfig,
    graph: Arc<Mutex<IncrementalEvalGraph>>,
    shutdown_flag: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();

    while !shutdown_flag.load(Ordering::Acquire) {
        workers.retain(|h| !h.is_finished());

        let (stream, _) = match bound.listener.accept() {
            Ok(pair) => pair,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };

        if shutdown_flag.load(Ordering::Acquire) {
            break;
        }

        let prev = active_conns.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_CONCURRENT_CONNECTIONS {
            active_conns.fetch_sub(1, Ordering::AcqRel);
            if let Ok(mut g) = graph.lock() {
                g.record_rejected_request();
            }
            let mut s = stream;
            let _ = s.set_write_timeout(Some(config.io_timeout));
            let _ = write_framed_json(
                &mut s,
                &HotResponse::Error {
                    code: "overloaded".to_string(),
                    message: "maximum concurrent hot-eval connections exceeded".to_string(),
                },
                config.max_response_bytes,
            );
            continue;
        }

        let conn_graph = Arc::clone(&graph);
        let conn_shutdown = Arc::clone(&shutdown_flag);
        let conn_config = config.clone();
        let conn_socket = bound.path.clone();
        let conn_counter = Arc::clone(&active_conns);

        if let Ok(handle) = thread::Builder::new().name("mantle-hot-eval-conn".to_string()).spawn(move || {
            handle_connection(stream, &conn_socket, &conn_config, &conn_graph, &conn_shutdown);
            conn_counter.fetch_sub(1, Ordering::AcqRel);
        }) {
            workers.push(handle);
        } else {
            active_conns.fetch_sub(1, Ordering::AcqRel);
        }
    }

    for worker in workers {
        let _ = worker.join();
    }
}

fn handle_connection(
    mut stream: UnixStream,
    socket_path: &Path,
    config: &HotDaemonConfig,
    graph: &Arc<Mutex<IncrementalEvalGraph>>,
    shutdown_flag: &Arc<AtomicBool>,
) {
    if stream.set_write_timeout(Some(config.io_timeout)).is_err() {
        return;
    }

    while !shutdown_flag.load(Ordering::Acquire) {
        let request = match read_request_with_shutdown(&mut stream, config, shutdown_flag) {
            Ok(Some(req)) => req,
            Ok(None) => break,
            Err(err) => {
                if let Ok(mut g) = graph.lock() {
                    g.record_rejected_request();
                }
                let response = error_to_wire(&err);
                let _ = write_framed_json(&mut stream, &response, config.max_response_bytes);
                break;
            }
        };

        let is_shutdown = matches!(request, HotRequest::Shutdown);
        let response = dispatch_request(request, graph, shutdown_flag);
        let write_res = write_framed_json(&mut stream, &response, config.max_response_bytes);

        if is_shutdown {
            let _ = stream.flush();
            let _ = UnixStream::connect(socket_path);
            break;
        }

        if write_res.is_err() {
            break;
        }
    }
}

fn read_request_with_shutdown(
    stream: &mut UnixStream,
    config: &HotDaemonConfig,
    shutdown_flag: &Arc<AtomicBool>,
) -> Result<Option<HotRequest>, HotDaemonError> {
    let poll_slice = IDLE_POLL_SLICE.min(config.io_timeout);
    stream.set_read_timeout(Some(poll_slice))?;

    let idle_start = Instant::now();
    let mut header = [0u8; WIRE_HEADER_LEN];

    // Wait for first byte of next frame while remaining responsive to shutdown and idle timeout.
    loop {
        if shutdown_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        match stream.read(&mut header[0..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if idle_start.elapsed() >= config.io_timeout {
                    return Ok(None);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(HotDaemonError::Io(err)),
        }
    }

    // Once a frame starts, enforce the configured bounded read timeout for the full frame.
    stream.set_read_timeout(Some(config.io_timeout))?;
    stream.read_exact(&mut header[1..WIRE_HEADER_LEN])?;

    let payload_len = parse_frame_header(&header, config.max_request_bytes)?;
    let mut payload = vec![0u8; payload_len];
    stream.read_exact(&mut payload)?;

    let request: HotRequest = serde_json::from_slice(&payload)
        .map_err(|err| HotDaemonError::Protocol(format!("malformed request JSON: {err}")))?;
    Ok(Some(request))
}

fn dispatch_request(
    request: HotRequest,
    graph: &Arc<Mutex<IncrementalEvalGraph>>,
    shutdown_flag: &Arc<AtomicBool>,
) -> HotResponse {
    match request {
        HotRequest::Shutdown => {
            shutdown_flag.store(true, Ordering::Release);
            HotResponse::ShutdownAck
        }
        HotRequest::Stats => match graph.lock() {
            Ok(g) => HotResponse::Stats(g.stats()),
            Err(_) => HotResponse::Error {
                code: "unavailable".to_string(),
                message: "daemon graph mutex poisoned".to_string(),
            },
        },
        HotRequest::InvalidatePath { path } => match graph.lock() {
            Ok(mut g) => {
                if path.as_os_str().is_empty() {
                    g.record_rejected_request();
                    return HotResponse::Error {
                        code: "invalid_request".to_string(),
                        message: "invalidate_path requires a non-empty path".to_string(),
                    };
                }
                let evicted_entries = g.invalidate_path(&path);
                HotResponse::Invalidated { evicted_entries }
            }
            Err(_) => HotResponse::Error {
                code: "unavailable".to_string(),
                message: "daemon graph mutex poisoned".to_string(),
            },
        },
        HotRequest::EvalFile {
            path,
            target_attr,
            import_paths,
        } => match graph.lock() {
            Ok(mut g) => match g.eval_file(&path, target_attr.as_deref(), &import_paths) {
                Ok(receipt) => HotResponse::EvalOk(Box::new(receipt_to_wire(receipt))),
                Err(err) => {
                    if matches!(err, HotDaemonError::InvalidRequest(_) | HotDaemonError::Io(_)) {
                        g.record_rejected_request();
                    }
                    error_to_wire(&err)
                }
            },
            Err(_) => HotResponse::Error {
                code: "unavailable".to_string(),
                message: "daemon graph mutex poisoned".to_string(),
            },
        },
        HotRequest::EvalBatch { paths } => match graph.lock() {
            Ok(mut g) => {
                let start = Instant::now();
                match g.eval_files_parallel_with_workers(&paths, &[]) {
                    Ok((receipts, worker_threads)) => HotResponse::BatchEvaluated {
                        receipts: receipts.into_iter().map(receipt_to_wire).collect(),
                        worker_threads,
                        elapsed_us: elapsed_micros(start),
                    },
                    Err(err) => {
                        if matches!(err, HotDaemonError::InvalidRequest(_) | HotDaemonError::Io(_)) {
                            g.record_rejected_request();
                        }
                        error_to_wire(&err)
                    }
                }
            }
            Err(_) => HotResponse::Error {
                code: "unavailable".to_string(),
                message: "daemon graph mutex poisoned".to_string(),
            },
        },
        HotRequest::ShellExport {
            path,
            target_attr,
            import_paths,
        } => match graph.lock() {
            Ok(mut g) => match g.shell_export(&path, target_attr.as_deref(), &import_paths) {
                Ok(receipt) => HotResponse::EvalOk(Box::new(receipt_to_wire(receipt))),
                Err(err) => {
                    if matches!(err, HotDaemonError::InvalidRequest(_) | HotDaemonError::Io(_)) {
                        g.record_rejected_request();
                    }
                    error_to_wire(&err)
                }
            },
            Err(_) => HotResponse::Error {
                code: "unavailable".to_string(),
                message: "daemon graph mutex poisoned".to_string(),
            },
        },
    }
}

fn validate_socket_parent(socket_path: &Path) -> Result<&Path, HotDaemonError> {
    if socket_path.as_os_str().is_empty() {
        return Err(HotDaemonError::UnsafeSocketPath("socket path must not be empty".to_string()));
    }
    let parent = socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| HotDaemonError::UnsafeSocketPath("socket path must include a parent directory".to_string()))?;

    let parent_meta = fs::symlink_metadata(parent).map_err(|err| {
        HotDaemonError::UnsafeSocketPath(format!("cannot stat socket parent '{}': {err}", parent.display()))
    })?;
    if parent_meta.file_type().is_symlink() {
        return Err(HotDaemonError::UnsafeSocketPath(format!(
            "socket parent directory '{}' must not be a symlink",
            parent.display()
        )));
    }
    if !parent_meta.file_type().is_dir() {
        return Err(HotDaemonError::UnsafeSocketPath(format!(
            "socket parent '{}' is not a directory",
            parent.display()
        )));
    }
    Ok(parent)
}

fn bind_safe_unix_socket(socket_path: &Path) -> Result<BoundUnixSocket, HotDaemonError> {
    let _parent = validate_socket_parent(socket_path)?;

    match fs::symlink_metadata(socket_path) {
        Ok(existing) => {
            if existing.file_type().is_symlink() {
                return Err(HotDaemonError::UnsafeSocketPath(format!(
                    "refusing to bind symlink socket path '{}'",
                    socket_path.display()
                )));
            }
            if !existing.file_type().is_socket() {
                return Err(HotDaemonError::UnsafeSocketPath(format!(
                    "refusing to overwrite non-socket path '{}'",
                    socket_path.display()
                )));
            }
            match UnixStream::connect(socket_path) {
                Ok(_) => {
                    return Err(HotDaemonError::UnsafeSocketPath(format!(
                        "socket '{}' is already active",
                        socket_path.display()
                    )));
                }
                Err(err) if err.kind() == ErrorKind::ConnectionRefused => {
                    fs::remove_file(socket_path)?;
                }
                Err(err) => {
                    return Err(HotDaemonError::UnsafeSocketPath(format!(
                        "refusing to replace existing socket '{}': {err}",
                        socket_path.display()
                    )));
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(HotDaemonError::Io(err)),
    }

    let listener = UnixListener::bind(socket_path)?;
    let bound_meta = match fs::symlink_metadata(socket_path) {
        Ok(meta) => meta,
        Err(err) => {
            let _ = fs::remove_file(socket_path);
            return Err(HotDaemonError::Io(err));
        }
    };
    if bound_meta.file_type().is_symlink() || !bound_meta.file_type().is_socket() {
        let _ = fs::remove_file(socket_path);
        return Err(HotDaemonError::UnsafeSocketPath(format!(
            "bound path '{}' is not a plain unix socket",
            socket_path.display()
        )));
    }

    if let Err(err) = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(socket_path);
        return Err(HotDaemonError::Io(err));
    }

    Ok(BoundUnixSocket {
        listener,
        path: socket_path.to_path_buf(),
        dev_ino: (bound_meta.dev(), bound_meta.ino()),
    })
}

fn validate_client_socket_path(socket_path: &Path) -> Result<(), HotDaemonError> {
    let _parent = validate_socket_parent(socket_path)?;
    let meta = fs::symlink_metadata(socket_path).map_err(|err| {
        HotDaemonError::UnsafeSocketPath(format!("cannot stat socket '{}': {err}", socket_path.display()))
    })?;
    if meta.file_type().is_symlink() {
        return Err(HotDaemonError::UnsafeSocketPath(format!(
            "refusing to connect to symlink socket '{}'",
            socket_path.display()
        )));
    }
    if !meta.file_type().is_socket() {
        return Err(HotDaemonError::UnsafeSocketPath(format!(
            "path '{}' is not a unix domain socket",
            socket_path.display()
        )));
    }
    Ok(())
}

fn write_framed_json<W: Write, T: Serialize>(
    writer: &mut W,
    value: &T,
    max_bytes: usize,
) -> Result<(), HotDaemonError> {
    let payload = serde_json::to_vec(value)
        .map_err(|err| HotDaemonError::Protocol(format!("failed to serialize RPC frame: {err}")))?;
    if payload.is_empty() {
        return Err(HotDaemonError::Protocol("cannot write empty RPC frame".to_string()));
    }
    if payload.len() > max_bytes {
        return Err(HotDaemonError::FrameTooLarge {
            len: payload.len(),
            max_bytes,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| HotDaemonError::FrameTooLarge {
        len: payload.len(),
        max_bytes,
    })?;

    let mut frame = Vec::with_capacity(WIRE_HEADER_LEN.saturating_add(payload.len()));
    frame.extend_from_slice(&HOT_EVAL_WIRE_MAGIC);
    frame.extend_from_slice(&len_u32.to_be_bytes());
    frame.extend_from_slice(&payload);
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

fn read_framed_json<R: Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<T, HotDaemonError> {
    let mut header = [0u8; WIRE_HEADER_LEN];
    reader.read_exact(&mut header)?;
    let payload_len = parse_frame_header(&header, max_bytes)?;
    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload)?;
    serde_json::from_slice(&payload)
        .map_err(|err| HotDaemonError::Protocol(format!("failed to decode RPC JSON payload: {err}")))
}

fn parse_frame_header(header: &[u8; WIRE_HEADER_LEN], max_bytes: usize) -> Result<usize, HotDaemonError> {
    if header[0..4] != HOT_EVAL_WIRE_MAGIC {
        return Err(HotDaemonError::Protocol("invalid hot-eval wire frame magic".to_string()));
    }
    let declared_len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    let len =
        usize::try_from(declared_len).map_err(|_| HotDaemonError::Protocol("frame length overflow".to_string()))?;
    if len == 0 {
        return Err(HotDaemonError::Protocol("empty RPC frame payload rejected".to_string()));
    }
    if len > max_bytes {
        return Err(HotDaemonError::FrameTooLarge { len, max_bytes });
    }
    Ok(len)
}

fn validate_import_paths(import_paths: &[PathBuf]) -> Result<(), HotDaemonError> {
    if import_paths.len() > MAX_IMPORT_PATHS {
        return Err(HotDaemonError::InvalidRequest(format!(
            "import_paths length {} exceeds ceiling {MAX_IMPORT_PATHS}",
            import_paths.len()
        )));
    }
    for path in import_paths {
        if path.as_os_str().is_empty() {
            return Err(HotDaemonError::InvalidRequest("import_paths must not contain empty paths".to_string()));
        }
    }
    Ok(())
}

fn validate_query_inputs(
    root_path: &Path,
    target_attr: Option<&str>,
    import_paths: &[PathBuf],
) -> Result<(), HotDaemonError> {
    if root_path.as_os_str().is_empty() {
        return Err(HotDaemonError::InvalidRequest("root_path must not be empty".to_string()));
    }
    validate_import_paths(import_paths)?;
    if let Some(attr) = target_attr {
        if attr.is_empty() || attr.len() > MAX_TARGET_ATTR_LEN {
            return Err(HotDaemonError::InvalidRequest(
                "target_attr must be non-empty and within length bounds".to_string(),
            ));
        }
        if attr.split('.').any(str::is_empty) {
            return Err(HotDaemonError::InvalidRequest(format!("target_attr '{attr}' contains an empty path segment")));
        }
    }
    Ok(())
}

fn canonicalize_regular_file(path: &Path) -> Result<PathBuf, HotDaemonError> {
    let canonical = fs::canonicalize(path)?;
    let meta = fs::metadata(&canonical)?;
    if !meta.is_file() {
        return Err(HotDaemonError::InvalidRequest(format!(
            "evaluation target '{}' is not a regular file",
            canonical.display()
        )));
    }
    Ok(canonical)
}

fn parallel_worker_count(task_count: usize) -> usize {
    if task_count <= 1 {
        return task_count;
    }
    let available = thread::available_parallelism().map(std::num::NonZeroUsize::get).unwrap_or(1);
    available.clamp(1, MAX_PARALLEL_EVAL_WORKERS).min(task_count)
}

fn eval_target_for_query(logical_query: &LogicalQuery) -> EvalTarget {
    match logical_query.target_attr.as_deref() {
        None => EvalTarget::FullJson,
        Some(attr) => EvalTarget::attr_path(attr.split('.')),
    }
}

fn evaluate_cold_query(
    logical_query: &LogicalQuery,
    os_imports: &[OsString],
    shared_imports: Option<&SharedImportCache>,
) -> Result<EvaluatedColdEntry, HotDaemonError> {
    let start = Instant::now();
    let discovered_map =
        watch_imports::source_dependencies_with_digests(&logical_query.root_canonical_path, os_imports, shared_imports)
            .map_err(|err| HotDaemonError::Eval(err.to_string()))?;
    let tracked_inputs = fingerprint_closure_from_digests(&discovered_map)?;
    let input_closure_blake3 = compute_input_closure_blake3(
        &logical_query.root_canonical_path,
        logical_query.target_attr.as_deref(),
        &logical_query.import_paths,
        logical_query.kind,
        &tracked_inputs,
    )?;

    let canonical_json = match logical_query.target_attr.as_deref() {
        None => evaluate_to_canonical_json(&logical_query.root_canonical_path, os_imports),
        Some(attr) => {
            let segments: Vec<String> = attr.split('.').map(str::to_owned).collect();
            evaluate_attr_to_canonical_json(&logical_query.root_canonical_path, os_imports, &segments)
        }
    }
    .map_err(|err| HotDaemonError::Eval(err.to_string()))?;

    let shell_export = match logical_query.kind {
        QueryKind::EvalFile => None,
        QueryKind::ShellExport => Some(extract_shell_export(&canonical_json)?),
    };

    let output_blake3 = blake3::hash(canonical_json.as_bytes()).to_hex().to_string();
    let key = EvalGraphKey {
        root_canonical_path: logical_query.root_canonical_path.clone(),
        target_attr: logical_query.target_attr.clone(),
        input_closure_blake3,
    };

    // Only admit the entry into the cache if none of the tracked files mutated mid-evaluation.
    let snapshot_stable = verify_tracked_inputs(&tracked_inputs).is_empty();
    let approx_bytes = estimate_entry_bytes(&key, &canonical_json, &tracked_inputs, shell_export.as_ref());
    let elapsed_us = elapsed_micros(start);

    Ok(EvaluatedColdEntry {
        entry: MemoEntry {
            key,
            canonical_json,
            output_blake3,
            shell_export,
            tracked_inputs,
            approx_bytes,
            last_used_seq: 0,
        },
        snapshot_stable,
        elapsed_us,
    })
}

fn evaluate_cold_queries_parallel(
    cold_queries: &[LogicalQuery],
    os_imports: &[OsString],
    worker_count: usize,
    shared_imports: &SharedImportCache,
) -> Result<Vec<EvaluatedColdEntry>, HotDaemonError> {
    if cold_queries.is_empty() {
        return Ok(Vec::new());
    }
    if worker_count <= 1 {
        let mut outcomes = Vec::with_capacity(cold_queries.len());
        for query in cold_queries {
            outcomes.push(evaluate_cold_query(query, os_imports, Some(shared_imports))?);
        }
        return Ok(outcomes);
    }

    let next_idx = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);

    let per_worker_results: Vec<Vec<(usize, Result<EvaluatedColdEntry, HotDaemonError>)>> = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let next_ref = &next_idx;
            let failed_ref = &failed;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    if failed_ref.load(Ordering::Acquire) {
                        break;
                    }
                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= cold_queries.len() {
                        break;
                    }
                    let res = evaluate_cold_query(&cold_queries[idx], os_imports, Some(shared_imports));
                    if res.is_err() {
                        failed_ref.store(true, Ordering::Release);
                    }
                    local.push((idx, res));
                }
                local
            }));
        }

        let mut collected = Vec::with_capacity(handles.len());
        for handle in handles {
            match handle.join() {
                Ok(worker_out) => collected.push(worker_out),
                Err(_) => {
                    failed.store(true, Ordering::Release);
                    collected.push(vec![(
                        0,
                        Err(HotDaemonError::Unavailable("parallel hot-eval worker thread panicked".to_string())),
                    )]);
                }
            }
        }
        collected
    });

    let mut slots: Vec<Option<Result<EvaluatedColdEntry, HotDaemonError>>> =
        (0..cold_queries.len()).map(|_| None).collect();
    for worker_out in per_worker_results {
        for (idx, res) in worker_out {
            if let Some(slot) = slots.get_mut(idx)
                && (slot.is_none() || res.is_err())
            {
                *slot = Some(res);
            }
        }
    }

    let mut first_err: Option<HotDaemonError> = None;
    let mut ordered = Vec::with_capacity(cold_queries.len());
    for slot in slots {
        match slot {
            Some(Ok(outcome)) if first_err.is_none() => ordered.push(outcome),
            Some(Err(err)) if first_err.is_none() => first_err = Some(err),
            _ => {}
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    if ordered.len() != cold_queries.len() {
        return Err(HotDaemonError::Unavailable(
            "parallel hot-eval batch did not produce all expected outcomes".to_string(),
        ));
    }
    Ok(ordered)
}

fn normalize_import_paths(import_paths: &[PathBuf]) -> Result<Vec<PathBuf>, HotDaemonError> {
    let mut normalized = Vec::with_capacity(import_paths.len());
    for path in import_paths {
        let resolved = match fs::canonicalize(path) {
            Ok(canon) => canon,
            Err(_) => normalize_path(path)?,
        };
        normalized.push(resolved);
    }
    Ok(normalized)
}

fn fingerprint_file(
    canonical_path: &Path,
    remaining_bytes: &mut u64,
) -> Result<TrackedFileFingerprint, HotDaemonError> {
    let file = File::open(canonical_path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(HotDaemonError::Eval(format!(
            "tracked dependency '{}' is not a regular file",
            canonical_path.display()
        )));
    }

    let len = meta.len();
    let limit = (*remaining_bytes).min(MAX_TRACKED_FILE_BYTES);
    if len > limit {
        return Err(HotDaemonError::Eval(format!(
            "tracked dependency '{}' ({len} bytes) exceeds budget ({limit} bytes)",
            canonical_path.display()
        )));
    }

    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));

    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    let read_bytes =
        u64::try_from(bytes.len()).map_err(|_| HotDaemonError::Eval("tracked file byte count overflow".to_string()))?;
    if read_bytes > limit {
        return Err(HotDaemonError::Eval(format!(
            "tracked dependency '{}' exceeded read limit",
            canonical_path.display()
        )));
    }
    *remaining_bytes = remaining_bytes.saturating_sub(read_bytes);

    let content_blake3 = blake3::hash(&bytes).to_hex().to_string();
    Ok(TrackedFileFingerprint {
        canonical_path: canonical_path.to_path_buf(),
        mtime_ns,
        len: read_bytes,
        content_blake3,
    })
}

fn fingerprint_closure(discovered: &[PathBuf]) -> Result<Vec<TrackedFileFingerprint>, HotDaemonError> {
    if discovered.is_empty() {
        return Err(HotDaemonError::Eval("discovered import closure must not be empty".to_string()));
    }
    let mut by_canonical: BTreeMap<PathBuf, TrackedFileFingerprint> = BTreeMap::new();
    let mut remaining_bytes = MAX_TRACKED_TOTAL_BYTES;

    for raw_path in discovered {
        let canonical = fs::canonicalize(raw_path)?;
        if by_canonical.contains_key(&canonical) {
            continue;
        }
        let fp = fingerprint_file(&canonical, &mut remaining_bytes)?;
        by_canonical.insert(canonical, fp);
    }

    Ok(by_canonical.into_values().collect())
}

fn fingerprint_closure_from_digests(
    discovered: &BTreeMap<PathBuf, ([u8; 32], usize)>,
) -> Result<Vec<TrackedFileFingerprint>, HotDaemonError> {
    if discovered.is_empty() {
        return Err(HotDaemonError::Eval("discovered import closure must not be empty".to_string()));
    }
    let mut by_canonical: BTreeMap<PathBuf, TrackedFileFingerprint> = BTreeMap::new();
    let mut total_bytes = 0_u64;

    for (raw_path, (digest, len_usize)) in discovered {
        let canonical = fs::canonicalize(raw_path)?;
        if by_canonical.contains_key(&canonical) {
            continue;
        }
        let len =
            u64::try_from(*len_usize).map_err(|_| HotDaemonError::Eval("tracked file byte count overflow".into()))?;
        if len > MAX_TRACKED_FILE_BYTES {
            return Err(HotDaemonError::Eval(format!(
                "tracked dependency '{}' ({len} bytes) exceeds budget ({MAX_TRACKED_FILE_BYTES} bytes)",
                canonical.display()
            )));
        }
        total_bytes = total_bytes.saturating_add(len);
        if total_bytes > MAX_TRACKED_TOTAL_BYTES {
            return Err(HotDaemonError::Eval(format!(
                "tracked dependency closure exceeds budget ({MAX_TRACKED_TOTAL_BYTES} bytes)"
            )));
        }
        let meta = fs::metadata(&canonical)?;
        if !meta.is_file() {
            return Err(HotDaemonError::Eval(format!(
                "tracked dependency '{}' is not a regular file",
                canonical.display()
            )));
        }
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        let content_blake3 = blake3::Hash::from_bytes(*digest).to_hex().to_string();
        by_canonical.insert(canonical.clone(), TrackedFileFingerprint {
            canonical_path: canonical,
            mtime_ns,
            len,
            content_blake3,
        });
    }

    Ok(by_canonical.into_values().collect())
}

/// Re-verify every tracked input file's `(mtime_ns, len, content_blake3)` in O(files).
///
/// Returns the exact canonical paths whose fingerprint changed or became unreadable.
fn verify_tracked_inputs(tracked: &[TrackedFileFingerprint]) -> Vec<PathBuf> {
    let mut changed = Vec::new();
    let mut remaining = MAX_TRACKED_TOTAL_BYTES;

    for expected in tracked {
        match fingerprint_file(&expected.canonical_path, &mut remaining) {
            Ok(current) => {
                if current.len != expected.len
                    || current.content_blake3 != expected.content_blake3
                    || current.mtime_ns != expected.mtime_ns
                {
                    // Treat identical content_blake3 + len with only an mtime bump as unchanged
                    // ONLY when content is cryptographically identical; any byte or size delta
                    // always invalidates immediately.
                    if current.len != expected.len || current.content_blake3 != expected.content_blake3 {
                        changed.push(expected.canonical_path.clone());
                    }
                }
            }
            Err(_) => {
                changed.push(expected.canonical_path.clone());
            }
        }
    }

    changed
}

fn compute_input_closure_blake3(
    canonical_root: &Path,
    target_attr: Option<&str>,
    normalized_imports: &[PathBuf],
    kind: QueryKind,
    tracked: &[TrackedFileFingerprint],
) -> Result<String, HotDaemonError> {
    let mut hasher = blake3::Hasher::new();
    hash_part(&mut hasher, CLOSURE_DOMAIN_V1)?;
    hash_part(&mut hasher, EVALUATOR_ID.as_bytes())?;
    hash_part(&mut hasher, EVALUATOR_VERSION.as_bytes())?;
    hash_part(&mut hasher, EMBEDDED_NICKEL_VERSION.as_bytes())?;
    hash_part(&mut hasher, stdlib::embedded_stdlib_blake3().as_bytes())?;
    hash_part(&mut hasher, kind.domain_tag())?;
    hash_part(&mut hasher, canonical_root.as_os_str().as_encoded_bytes())?;

    match target_attr {
        Some(attr) => {
            hash_part(&mut hasher, b"attr")?;
            hash_part(&mut hasher, attr.as_bytes())?;
        }
        None => {
            hash_part(&mut hasher, b"full")?;
        }
    }

    hash_count(&mut hasher, normalized_imports.len())?;
    for imp in normalized_imports {
        hash_part(&mut hasher, imp.as_os_str().as_encoded_bytes())?;
    }

    hash_count(&mut hasher, tracked.len())?;
    for fp in tracked {
        hash_part(&mut hasher, fp.canonical_path.as_os_str().as_encoded_bytes())?;
        hash_part(&mut hasher, &fp.len.to_le_bytes())?;
        hash_part(&mut hasher, fp.content_blake3.as_bytes())?;
    }

    Ok(hasher.finalize().to_hex().to_string())
}

fn hash_part(hasher: &mut blake3::Hasher, bytes: &[u8]) -> Result<(), HotDaemonError> {
    hash_count(hasher, bytes.len())?;
    hasher.update(bytes);
    Ok(())
}

fn hash_count(hasher: &mut blake3::Hasher, count: usize) -> Result<(), HotDaemonError> {
    let len = u64::try_from(count).map_err(|_| HotDaemonError::Eval("hash length overflow".to_string()))?;
    hasher.update(&len.to_le_bytes());
    Ok(())
}

fn extract_shell_export(canonical_json: &str) -> Result<ShellExportPayload, HotDaemonError> {
    let parsed: serde_json::Value = serde_json::from_str(canonical_json)
        .map_err(|err| HotDaemonError::Eval(format!("shell export JSON parse error: {err}")))?;
    let Some(root_obj) = parsed.as_object() else {
        return Err(HotDaemonError::Eval("shell export target must evaluate to a Nickel record".to_string()));
    };

    let mut env = BTreeMap::new();
    if let Some(env_val) = root_obj.get("env") {
        let Some(env_obj) = env_val.as_object() else {
            return Err(HotDaemonError::Eval("shell export field 'env' must be a record".to_string()));
        };
        if env_obj.len() > MAX_SHELL_ENV_VARS {
            return Err(HotDaemonError::Eval(format!(
                "shell export 'env' has {} variables (max {MAX_SHELL_ENV_VARS})",
                env_obj.len()
            )));
        }
        for (k, v) in env_obj {
            validate_env_key(k)?;
            let rendered = render_env_scalar(k, v)?;
            env.insert(k.clone(), rendered);
        }
    } else {
        for (k, v) in root_obj {
            if matches!(k.as_str(), "path_prepend" | "paths" | "shell_hook") {
                continue;
            }
            if is_valid_env_key(k)
                && let Ok(rendered) = render_env_scalar(k, v)
            {
                if env.len() >= MAX_SHELL_ENV_VARS {
                    return Err(HotDaemonError::Eval(format!(
                        "shell export exceeds maximum of {MAX_SHELL_ENV_VARS} variables"
                    )));
                }
                env.insert(k.clone(), rendered);
            }
        }
    }

    let mut path_prepend = Vec::new();
    let path_field = root_obj.get("path_prepend").or_else(|| root_obj.get("paths"));
    if let Some(val) = path_field {
        let Some(items) = val.as_array() else {
            return Err(HotDaemonError::Eval("shell export path list must be an array of strings".to_string()));
        };
        for item in items {
            let Some(entry) = item.as_str() else {
                return Err(HotDaemonError::Eval("shell export path list entry must be a string".to_string()));
            };
            if entry.is_empty() || entry.contains('\0') || entry.contains('\n') {
                return Err(HotDaemonError::Eval(
                    "shell export path entry must be non-empty without NUL or newline".to_string(),
                ));
            }
            path_prepend.push(entry.to_owned());
        }
    }

    let shell_hook = match root_obj.get("shell_hook") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(hook)) => {
            if hook.contains('\0') {
                return Err(HotDaemonError::Eval("shell_hook must not contain NUL bytes".to_string()));
            }
            Some(hook.clone())
        }
        Some(_) => {
            return Err(HotDaemonError::Eval("shell_hook must be a string".to_string()));
        }
    };

    let mut export_script = String::new();
    for (key, value) in &env {
        export_script.push_str("export ");
        export_script.push_str(key);
        export_script.push('=');
        export_script.push_str(&shell_single_quote(value));
        export_script.push('\n');
    }
    if !path_prepend.is_empty() {
        let joined = path_prepend.join(":");
        export_script.push_str("export PATH=");
        export_script.push_str(&shell_single_quote(&joined));
        export_script.push_str(":\"$PATH\"\n");
    }

    Ok(ShellExportPayload {
        canonical_json: canonical_json.to_owned(),
        env,
        path_prepend,
        shell_hook,
        export_script,
    })
}

fn is_valid_env_key(key: &str) -> bool {
    !key.is_empty()
        && !key.as_bytes()[0].is_ascii_digit()
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn validate_env_key(key: &str) -> Result<(), HotDaemonError> {
    if !is_valid_env_key(key) {
        return Err(HotDaemonError::Eval(format!("invalid shell environment variable name '{key}'")));
    }
    Ok(())
}

fn render_env_scalar(key: &str, value: &serde_json::Value) -> Result<String, HotDaemonError> {
    let rendered = match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        _ => {
            return Err(HotDaemonError::Eval(format!(
                "shell environment variable '{key}' must be a string, number, or bool"
            )));
        }
    };
    if rendered.contains('\0') {
        return Err(HotDaemonError::Eval(format!("shell environment variable '{key}' contains NUL byte")));
    }
    Ok(rendered)
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn estimate_entry_bytes(
    key: &EvalGraphKey,
    canonical_json: &str,
    tracked_inputs: &[TrackedFileFingerprint],
    shell_export: Option<&ShellExportPayload>,
) -> usize {
    let mut total = key.root_canonical_path.as_os_str().len();
    total = total.saturating_add(key.target_attr.as_ref().map_or(0, String::len));
    total = total.saturating_add(key.input_closure_blake3.len());
    total = total.saturating_add(canonical_json.len());
    total = total.saturating_add(BLAKE3_HEX_LEN);
    for fp in tracked_inputs {
        total = total.saturating_add(fp.canonical_path.as_os_str().len().saturating_add(BLAKE3_HEX_LEN + 24));
    }
    if let Some(shell) = shell_export {
        total = total.saturating_add(shell.canonical_json.len());
        total = total.saturating_add(shell.export_script.len());
        for (k, v) in &shell.env {
            total = total.saturating_add(k.len().saturating_add(v.len()));
        }
        for p in &shell.path_prepend {
            total = total.saturating_add(p.len());
        }
        if let Some(hook) = &shell.shell_hook {
            total = total.saturating_add(hook.len());
        }
    }
    total
}

fn elapsed_micros(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn receipt_from_entry(entry: &MemoEntry, outcome: CacheOutcome, eval_elapsed_us: u64) -> VerifiedHotEvalReceipt {
    mint_receipt(
        entry.key.clone(),
        outcome,
        entry.canonical_json.clone(),
        entry.output_blake3.clone(),
        entry.tracked_inputs.clone(),
        entry.shell_export.clone(),
        eval_elapsed_us,
    )
}

fn mint_receipt(
    key: EvalGraphKey,
    outcome: CacheOutcome,
    canonical_json: String,
    output_blake3: String,
    tracked_inputs: Vec<TrackedFileFingerprint>,
    shell_export: Option<ShellExportPayload>,
    eval_elapsed_us: u64,
) -> VerifiedHotEvalReceipt {
    debug_assert!(crate::parse_blake3_hex(&key.input_closure_blake3).is_ok());
    debug_assert!(crate::parse_blake3_hex(&output_blake3).is_ok());
    debug_assert!(!tracked_inputs.is_empty());

    VerifiedHotEvalReceipt {
        schema: HOT_EVAL_SCHEMA_V1.to_string(),
        key,
        outcome,
        canonical_json,
        output_blake3,
        tracked_inputs,
        shell_export,
        eval_elapsed_us,
        _seal: (),
    }
}

fn receipt_to_wire(receipt: VerifiedHotEvalReceipt) -> EvalResponseWire {
    EvalResponseWire {
        schema: receipt.schema,
        key: receipt.key,
        outcome: receipt.outcome,
        canonical_json: receipt.canonical_json,
        output_blake3: receipt.output_blake3,
        tracked_inputs: receipt.tracked_inputs,
        shell_export: receipt.shell_export,
        eval_elapsed_us: receipt.eval_elapsed_us,
    }
}

fn verify_wire_receipt(
    wire: EvalResponseWire,
    expect_shell_export: bool,
) -> Result<VerifiedHotEvalReceipt, HotDaemonError> {
    if wire.schema != HOT_EVAL_SCHEMA_V1 {
        return Err(HotDaemonError::Protocol(format!("unexpected receipt schema '{}'", wire.schema)));
    }
    if crate::parse_blake3_hex(&wire.key.input_closure_blake3).is_err() {
        return Err(HotDaemonError::Protocol("receipt carries invalid input_closure_blake3".to_string()));
    }
    if crate::parse_blake3_hex(&wire.output_blake3).is_err() {
        return Err(HotDaemonError::Protocol("receipt carries invalid output_blake3".to_string()));
    }
    let actual_output_blake3 = blake3::hash(wire.canonical_json.as_bytes()).to_hex();
    if actual_output_blake3.as_str() != wire.output_blake3 {
        return Err(HotDaemonError::Protocol("receipt output_blake3 integrity mismatch".to_string()));
    }
    if wire.tracked_inputs.is_empty() {
        return Err(HotDaemonError::Protocol("receipt must track at least one input file".to_string()));
    }
    for fp in &wire.tracked_inputs {
        if crate::parse_blake3_hex(&fp.content_blake3).is_err() {
            return Err(HotDaemonError::Protocol("receipt tracked input carries invalid content_blake3".to_string()));
        }
    }
    if expect_shell_export {
        let Some(shell) = wire.shell_export.as_ref() else {
            return Err(HotDaemonError::Protocol("shell_export response missing shell payload".to_string()));
        };
        if shell.canonical_json != wire.canonical_json {
            return Err(HotDaemonError::Protocol("shell_export payload canonical_json mismatch".to_string()));
        }
    }

    Ok(mint_receipt(
        wire.key,
        wire.outcome,
        wire.canonical_json,
        wire.output_blake3,
        wire.tracked_inputs,
        wire.shell_export,
        wire.eval_elapsed_us,
    ))
}

fn error_to_wire(err: &HotDaemonError) -> HotResponse {
    let code = match err {
        HotDaemonError::InvalidConfig(_) => "invalid_config",
        HotDaemonError::InvalidRequest(_) => "invalid_request",
        HotDaemonError::UnsafeSocketPath(_) => "unsafe_socket_path",
        HotDaemonError::FrameTooLarge { .. } => "frame_too_large",
        HotDaemonError::Protocol(_) => "protocol_error",
        HotDaemonError::Eval(_) => "eval_error",
        HotDaemonError::Io(_) => "io_error",
        HotDaemonError::Unavailable(_) => "unavailable",
    };
    HotResponse::Error {
        code: code.to_string(),
        message: err.to_string(),
    }
}

fn map_remote_error(code: &str, message: String) -> HotDaemonError {
    match code {
        "invalid_config" => HotDaemonError::InvalidConfig(message),
        "invalid_request" => HotDaemonError::InvalidRequest(message),
        "unsafe_socket_path" => HotDaemonError::UnsafeSocketPath(message),
        "frame_too_large" => HotDaemonError::Protocol(message),
        "protocol_error" => HotDaemonError::Protocol(message),
        "eval_error" => HotDaemonError::Eval(message),
        "unavailable" => HotDaemonError::Unavailable(message),
        _ => HotDaemonError::Eval(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_graph_hits_warm_without_re_evaluating_nickel() {
        let dir = tempfile::tempdir().unwrap();
        let dep = dir.path().join("dep.ncl");
        let main = dir.path().join("main.ncl");
        fs::write(&dep, r#"{ version = "1.0.0", port = 8080 }"#).unwrap();
        fs::write(&main, r#"let d = import "dep.ncl" in { service = "mantle", cfg = d }"#).unwrap();

        let mut graph = IncrementalEvalGraph::default();
        let cold = graph.eval_file(&main, None, &[]).unwrap();
        assert_eq!(cold.outcome(), CacheOutcome::Miss);
        assert_eq!(cold.schema(), HOT_EVAL_SCHEMA_V1);
        assert_eq!(cold.tracked_inputs().len(), 2);
        assert_eq!(graph.stats().nickel_evals, 1);
        assert_eq!(graph.stats().hits, 0);

        let warm = graph.eval_file(&main, None, &[]).unwrap();
        assert_eq!(warm.outcome(), CacheOutcome::Hit);
        assert_eq!(warm.canonical_json(), cold.canonical_json());
        assert_eq!(warm.key(), cold.key());
        assert_eq!(warm.output_blake3(), cold.output_blake3());
        assert_eq!(graph.stats().nickel_evals, 1);
        assert_eq!(graph.stats().hits, 1);
    }

    #[test]
    fn single_file_edit_invalidates_only_dependent_entries() {
        let dir = tempfile::tempdir().unwrap();
        let leaf_a = dir.path().join("leaf_a.ncl");
        let leaf_b = dir.path().join("leaf_b.ncl");
        let root_a = dir.path().join("root_a.ncl");
        let root_b = dir.path().join("root_b.ncl");

        fs::write(&leaf_a, r#"{ msg = "v1" }"#).unwrap();
        fs::write(&leaf_b, r#"{ msg = "stable" }"#).unwrap();
        fs::write(&root_a, r#"let l = import "leaf_a.ncl" in { a = l.msg }"#).unwrap();
        fs::write(&root_b, r#"let l = import "leaf_b.ncl" in { b = l.msg }"#).unwrap();

        let mut graph = IncrementalEvalGraph::default();
        let a1 = graph.eval_file(&root_a, None, &[]).unwrap();
        let b1 = graph.eval_file(&root_b, None, &[]).unwrap();
        assert_eq!(a1.outcome(), CacheOutcome::Miss);
        assert_eq!(b1.outcome(), CacheOutcome::Miss);
        assert_eq!(graph.stats().nickel_evals, 2);

        // Same-length 1-file edit to leaf_a (tests content_blake3 even if coarse mtime ties).
        fs::write(&leaf_a, r#"{ msg = "v2" }"#).unwrap();

        let a2 = graph.eval_file(&root_a, None, &[]).unwrap();
        assert_eq!(a2.outcome(), CacheOutcome::Miss);
        assert_ne!(a2.key().input_closure_blake3, a1.key().input_closure_blake3);
        let parsed_a2: serde_json::Value = serde_json::from_str(a2.canonical_json()).unwrap();
        assert_eq!(parsed_a2["a"], "v2");
        assert_eq!(graph.stats().nickel_evals, 3);
        assert_eq!(graph.stats().invalidations, 1);

        // Unrelated root_b stays hot in the memo graph!
        let b2 = graph.eval_file(&root_b, None, &[]).unwrap();
        assert_eq!(b2.outcome(), CacheOutcome::Hit);
        assert_eq!(b2.canonical_json(), b1.canonical_json());
        assert_eq!(graph.stats().nickel_evals, 3);
        assert_eq!(graph.stats().hits, 1);
    }

    #[test]
    fn bounded_deterministic_lru_evicts_least_recently_used() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("f1.ncl");
        let f2 = dir.path().join("f2.ncl");
        let f3 = dir.path().join("f3.ncl");
        fs::write(&f1, r#"{ id = 1 }"#).unwrap();
        fs::write(&f2, r#"{ id = 2 }"#).unwrap();
        fs::write(&f3, r#"{ id = 3 }"#).unwrap();

        let cfg = HotDaemonConfig {
            max_entries: 2,
            ..HotDaemonConfig::default()
        };
        let mut graph = IncrementalEvalGraph::with_config(cfg).unwrap();

        assert_eq!(graph.eval_file(&f1, None, &[]).unwrap().outcome(), CacheOutcome::Miss);
        assert_eq!(graph.eval_file(&f2, None, &[]).unwrap().outcome(), CacheOutcome::Miss);
        // Touch f1 so f2 becomes the LRU victim.
        assert_eq!(graph.eval_file(&f1, None, &[]).unwrap().outcome(), CacheOutcome::Hit);
        // Insert f3 -> evicts f2 deterministically.
        assert_eq!(graph.eval_file(&f3, None, &[]).unwrap().outcome(), CacheOutcome::Miss);

        assert_eq!(graph.stats().entries, 2);
        assert_eq!(graph.stats().evictions, 1);
        assert_eq!(graph.eval_file(&f1, None, &[]).unwrap().outcome(), CacheOutcome::Hit);
        assert_eq!(graph.eval_file(&f2, None, &[]).unwrap().outcome(), CacheOutcome::Miss);
    }

    #[test]
    fn shell_export_extracts_sorted_env_and_quotes_safely() {
        let dir = tempfile::tempdir().unwrap();
        let shell_ncl = dir.path().join("shell.ncl");
        fs::write(
            &shell_ncl,
            r#"{
              dev = {
                env = {
                  Z_FLAG = "it's ok",
                  A_COUNT = 4,
                  M_BOOL = true,
                },
                path_prepend = ["/mantle/store/aaa-rust/bin", "/mantle/store/bbb-cc/bin"],
                shell_hook = "echo mantle-ready",
              },
            }"#,
        )
        .unwrap();

        let mut graph = IncrementalEvalGraph::default();
        let receipt = graph.shell_export(&shell_ncl, Some("dev"), &[]).unwrap();
        assert_eq!(receipt.outcome(), CacheOutcome::Miss);
        let shell = receipt.shell_export().expect("shell_export payload present");
        assert_eq!(shell.env.get("A_COUNT").map(String::as_str), Some("4"));
        assert_eq!(shell.env.get("M_BOOL").map(String::as_str), Some("true"));
        assert_eq!(shell.env.get("Z_FLAG").map(String::as_str), Some("it's ok"));
        assert_eq!(shell.path_prepend, vec!["/mantle/store/aaa-rust/bin", "/mantle/store/bbb-cc/bin"]);
        assert_eq!(shell.shell_hook.as_deref(), Some("echo mantle-ready"));
        assert!(shell.export_script.contains("export A_COUNT='4'\n"));
        assert!(shell.export_script.contains("export Z_FLAG='it'\\''s ok'\n"));
        assert!(
            shell
                .export_script
                .contains("export PATH='/mantle/store/aaa-rust/bin:/mantle/store/bbb-cc/bin':\"$PATH\"\n")
        );

        // Second call hits warm cache with 0 Nickel evals.
        let hit = graph.shell_export(&shell_ncl, Some("dev"), &[]).unwrap();
        assert_eq!(hit.outcome(), CacheOutcome::Hit);
        assert_eq!(hit.shell_export(), receipt.shell_export());
        assert_eq!(graph.stats().nickel_evals, 1);
    }

    #[test]
    fn frame_header_rejects_oversized_and_bad_magic() {
        let bad_magic = [b'B', b'A', b'D', b'!', 0, 0, 0, 10];
        assert!(matches!(parse_frame_header(&bad_magic, 1024), Err(HotDaemonError::Protocol(_))));

        let mut oversized = [0u8; 8];
        oversized[0..4].copy_from_slice(&HOT_EVAL_WIRE_MAGIC);
        oversized[4..8].copy_from_slice(&4096_u32.to_be_bytes());
        assert!(matches!(
            parse_frame_header(&oversized, 1024),
            Err(HotDaemonError::FrameTooLarge {
                len: 4096,
                max_bytes: 1024,
            })
        ));
    }

    #[test]
    fn parallel_eval_matches_sequential_digests_and_lexical_lru_determinism() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared.ncl");
        fs::write(&shared, r#"{ scale = 3, tag = "mantle-parallel" }"#).unwrap();

        let shard_count = 20_usize;
        let mut lexical_paths = Vec::with_capacity(shard_count);
        for idx in 0..shard_count {
            let path = dir.path().join(format!("shard_{idx:02}.ncl"));
            fs::write(
                &path,
                format!("let s = import \"shared.ncl\" in {{ id = {idx}, scaled = {idx} * s.scale, tag = s.tag }}"),
            )
            .unwrap();
            lexical_paths.push(path);
        }

        // Sequential baseline in lexical order.
        let mut seq_graph = IncrementalEvalGraph::default();
        let mut seq_receipts = Vec::with_capacity(shard_count);
        for path in &lexical_paths {
            seq_receipts.push(seq_graph.eval_file(path, None, &[]).unwrap());
        }

        // Parallel evaluation with reversed input order (proves both input-order return mapping
        // and deterministic lexical merge order regardless of scheduling or input permutation).
        let reversed_paths: Vec<PathBuf> = lexical_paths.iter().rev().cloned().collect();
        let mut par_graph = IncrementalEvalGraph::default();
        let par_receipts = par_graph.eval_files_parallel(&reversed_paths, &[]).unwrap();
        assert_eq!(par_receipts.len(), shard_count);

        for (rev_idx, par_receipt) in par_receipts.iter().enumerate() {
            let seq_receipt = &seq_receipts[shard_count - 1 - rev_idx];
            assert_eq!(par_receipt.outcome(), CacheOutcome::Miss);
            assert_eq!(par_receipt.key(), seq_receipt.key());
            assert_eq!(par_receipt.canonical_json(), seq_receipt.canonical_json());
            assert_eq!(par_receipt.output_blake3(), seq_receipt.output_blake3());
            assert_eq!(par_receipt.tracked_inputs(), seq_receipt.tracked_inputs());
        }
        assert_eq!(par_graph.stats(), seq_graph.stats());

        // Second parallel call hits 100% warm cache with 0 additional Nickel evals.
        let warm_receipts = par_graph.eval_files_parallel(&lexical_paths, &[]).unwrap();
        assert_eq!(warm_receipts.len(), shard_count);
        for (idx, warm_receipt) in warm_receipts.iter().enumerate() {
            assert_eq!(warm_receipt.outcome(), CacheOutcome::Hit);
            assert_eq!(warm_receipt.key(), seq_receipts[idx].key());
            assert_eq!(warm_receipt.output_blake3(), seq_receipts[idx].output_blake3());
        }
        assert_eq!(par_graph.stats().nickel_evals, shard_count as u64);
        assert_eq!(par_graph.stats().hits, shard_count as u64);

        // Tight LRU capacity: reversed parallel batch must admit in lexical order and retain the
        // exact same 4 lexically-last entries as sequential lexical evaluation.
        let tight_cfg = HotDaemonConfig {
            max_entries: 4,
            ..HotDaemonConfig::default()
        };
        let mut seq_tight = IncrementalEvalGraph::with_config(tight_cfg.clone()).unwrap();
        for path in &lexical_paths {
            let _ = seq_tight.eval_file(path, None, &[]).unwrap();
        }
        let mut par_tight = IncrementalEvalGraph::with_config(tight_cfg).unwrap();
        let _ = par_tight.eval_files_parallel(&reversed_paths, &[]).unwrap();
        assert_eq!(par_tight.stats(), seq_tight.stats());
        for (idx, path) in lexical_paths.iter().enumerate() {
            let seq_out = seq_tight.eval_file(path, None, &[]).unwrap().outcome();
            let par_out = par_tight.eval_file(path, None, &[]).unwrap().outcome();
            assert_eq!(par_out, seq_out, "LRU eviction mismatch at shard index {idx}");
        }
    }

    #[test]
    fn parallel_eval_batch_over_af_unix_ipc_verifies_receipts_and_invalidates_incrementally() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for idx in 0..8_usize {
            let path = dir.path().join(format!("mod_{idx:02}.ncl"));
            fs::write(&path, format!("{{ idx = {idx}, rev = \"v1\" }}")).unwrap();
            paths.push(path);
        }

        let sock = dir.path().join("batch-ipc.sock");
        let mut daemon = HotEvalDaemon::bind(&sock, HotDaemonConfig::default()).unwrap();
        let mut client = HotEvalClient::connect(&sock).unwrap();

        // Cold parallel batch over 1-RTT AF_UNIX IPC (including a duplicate path to verify accounting).
        let mut batch_with_dup = paths.clone();
        batch_with_dup.push(paths[0].clone());
        let cold_receipts = client.eval_batch(&batch_with_dup).unwrap();
        assert_eq!(cold_receipts.len(), paths.len() + 1);
        for (idx, receipt) in cold_receipts[..paths.len()].iter().enumerate() {
            assert_eq!(receipt.outcome(), CacheOutcome::Miss);
            assert_eq!(receipt.schema(), HOT_EVAL_SCHEMA_V1);
            assert!(receipt.canonical_json().contains(&format!("\"idx\":{idx}")));
        }
        assert_eq!(cold_receipts[paths.len()].outcome(), CacheOutcome::Hit);
        assert_eq!(cold_receipts[paths.len()].output_blake3(), cold_receipts[0].output_blake3());

        let stats_cold = client.stats().unwrap();
        assert_eq!(stats_cold.nickel_evals, paths.len() as u64);
        assert_eq!(stats_cold.misses, paths.len() as u64);
        assert_eq!(stats_cold.hits, 1);

        // Edit 1 shard -> next eval_batch re-evaluates ONLY that shard; 7/8 stay Hit.
        fs::write(&paths[3], r#"{ idx = 3, rev = "v2" }"#).unwrap();
        let post_edit_receipts = client.eval_batch(&paths).unwrap();
        for (idx, receipt) in post_edit_receipts.iter().enumerate() {
            if idx == 3 {
                assert_eq!(receipt.outcome(), CacheOutcome::Miss);
                assert!(receipt.canonical_json().contains("\"v2\""));
            } else {
                assert_eq!(receipt.outcome(), CacheOutcome::Hit);
                assert_eq!(receipt.output_blake3(), cold_receipts[idx].output_blake3());
            }
        }
        let stats_after = client.stats().unwrap();
        assert_eq!(stats_after.nickel_evals, (paths.len() + 1) as u64);

        // Fail-closed oversized batch and empty path without crashing daemon.
        let too_many: Vec<PathBuf> = (0..=MAX_BATCH_PATHS).map(|_| paths[0].clone()).collect();
        assert!(matches!(client.eval_batch(&too_many), Err(HotDaemonError::InvalidRequest(_))));
        assert!(matches!(client.eval_batch(&[PathBuf::new()]), Err(HotDaemonError::InvalidRequest(_))));
        assert_eq!(client.eval_batch(&[]).unwrap().len(), 0);

        client.shutdown().unwrap();
        daemon.shutdown().unwrap();
    }

    #[test]
    fn persistent_disk_cache_survives_hot_daemon_restart_and_invalidates_leaf_edit() {
        let dir = tempfile::tempdir().unwrap();
        let disk_dir = dir.path().join("l2-disk-cache");
        let leaf = dir.path().join("leaf.ncl");
        let entry = dir.path().join("entry.ncl");
        fs::write(&leaf, "{ version = \"v1\", count = 41 }").unwrap();
        fs::write(&entry, "let l = import \"leaf.ncl\" in { ver = l.version, total = l.count + 1 }").unwrap();

        let sock = dir.path().join("restart.sock");

        // Daemon 1: cold eval persists to L2 disk cache.
        let cold_json;
        let cold_blake3;
        {
            let mut d1 = HotEvalDaemon::bind_with_disk_cache(&sock, HotDaemonConfig::default(), &disk_dir).unwrap();
            let mut c1 = HotEvalClient::connect(&sock).unwrap();
            let r1 = c1.eval_file(&entry, None, &[]).unwrap();
            assert_eq!(r1.outcome(), CacheOutcome::Miss);
            assert_eq!(r1.tracked_inputs().len(), 2);
            cold_json = r1.canonical_json().to_string();
            cold_blake3 = r1.output_blake3().to_string();
            assert_eq!(c1.stats().unwrap().nickel_evals, 1);
            c1.shutdown().unwrap();
            d1.shutdown().unwrap();
        }

        // Daemon 2 (brand new process state, same L2 disk dir): hits immediately with 0 Nickel evals!
        {
            let mut d2 = HotEvalDaemon::bind_with_disk_cache(&sock, HotDaemonConfig::default(), &disk_dir).unwrap();
            let mut c2 = HotEvalClient::connect(&sock).unwrap();
            let r2 = c2.eval_file(&entry, None, &[]).unwrap();
            assert_eq!(r2.outcome(), CacheOutcome::Hit, "restarted daemon must hit persistent L2 disk cache");
            assert_eq!(r2.canonical_json(), cold_json);
            assert_eq!(r2.output_blake3(), cold_blake3);
            assert_eq!(c2.stats().unwrap().nickel_evals, 0);
            assert_eq!(c2.stats().unwrap().hits, 1);

            // Edit leaf.ncl -> immediate invalidation and fresh eval!
            fs::write(&leaf, "{ version = \"v2\", count = 99 }").unwrap();
            let r3 = c2.eval_file(&entry, None, &[]).unwrap();
            assert_eq!(r3.outcome(), CacheOutcome::Miss);
            assert!(r3.canonical_json().contains("\"v2\""));
            assert!(r3.canonical_json().contains("100"));
            assert_eq!(c2.stats().unwrap().nickel_evals, 1);

            c2.shutdown().unwrap();
            d2.shutdown().unwrap();
        }
    }
}
