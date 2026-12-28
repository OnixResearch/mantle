//! Production [`BuildDerivationHook`] for `mantle store serve-grpc`, plus socket-activated
//! `systemd --user` unit rendering and listener adoption.
//!
//! [`MantleBuildDerivationHook`] executes `nix.remote.NixRemote/BuildDerivation` requests
//! (`iets --builder grpc://...`, `Mic92/nix-grpc-store`) against Mantle's [`StoreHandle`]:
//!
//! 1. Fast path: every declared output is already registered in the store, present in
//!    `host_store_root` / `user_store_dir` (adopted into the store), or substitutable from the
//!    configured binary caches -> `AlreadyValid` / `Substituted` with exact output PathInfos.
//! 2. Build path: materialise the input closure, run `drv.builder` with a clean Nix-compatible
//!    environment inside an isolated `NIX_BUILD_TOP`, either directly against a writable physical
//!    store (`Direct`) or inside an unprivileged user+mount namespace with an overlayfs mounted
//!    over the logical store prefix (`UserNamespaceOverlay`), honouring `build_timeout` /
//!    `max_silent_time`.
//! 3. Builder stdout/stderr lines are forwarded in real time to an optional observer channel,
//!    persisted to `build_logs_dir/<drv>.log` (served by `GetBuildLog`), and returned as
//!    `BuildDerivationChunk::log_line` events.
//! 4. Outputs are verified (fixed-output hashes included), reference-scanned, hashed with
//!    `crunch_nar` (cross-checked against the castore NAR rendering so `FetchNars` is byte-exact),
//!    ingested into the [`StoreHandle`], and exported to `host_store_root` (if writable) or
//!    `user_store_dir`.
//!
//! Every build failure is reported as a clean [`WireBuildResult`] (`PermanentFailure`,
//! `TimedOut`, `OutputRejected`, `LogLimitExceeded`, `MiscFailure`); only malformed requests
//! surface as gRPC [`Status`] errors.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::io::Cursor;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crunch_nar::CaseHackPolicy;
use crunch_nar::FilesystemNarRequest;
use crunch_store::StoreHandle;
use crunch_store::cache_auth::CacheAuthConfig;
use crunch_store::export_castore_to_disk;
use crunch_store::multi_cache::MultiCacheClient;
use crunch_store::multi_cache::MultiCachePullOptions;
use crunch_store::nix_grpc_server::BuildDerivationHook;
use crunch_store::nix_grpc_server::BuildDerivationHookOutput;
use crunch_store::nix_grpc_server::BuildDerivationHookRequest;
use crunch_store::nix_grpc_server::NixGrpcServerConfig;
use crunch_store::nix_grpc_server::NixRemoteService;
use crunch_store::nix_grpc_server::WireBasicDerivation;
use crunch_store::nix_grpc_server::WireBuildResult;
use crunch_store::nix_grpc_server::WireUnkeyedValidPathInfo;
use crunch_store::nix_grpc_server::WireValidPathInfo;
use crunch_store::nix_grpc_server::decode_build_result;
use crunch_store::nix_grpc_server::decode_unkeyed_valid_path_info;
use crunch_store::nix_grpc_server::encode_basic_derivation;
use crunch_store::nix_grpc_server::parse_basic_derivation;
use crunch_store::nix_grpc_server::proto::BuildDerivationRequest;
use crunch_store::nix_grpc_server::proto::FetchNarsRequest;
use crunch_store::nix_grpc_server::proto::build_derivation_chunk;
use crunch_store::nix_grpc_server::proto::nix_remote_client::NixRemoteClient;
use futures::StreamExt;
use nix_compat::narinfo::Signature;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::nixbase32;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use sha2::Digest as _;
use sha2::Sha256;
use snix_castore::Node;
use snix_castore::refscan::ReferenceScanner;
use snix_store::nar::ingest_nar_and_hash;
use snix_store::path_info::PathInfo;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tonic::Status;

/// Nix `BuildResult::Status` discriminants (protocol 1.37) emitted by this builder.
pub mod build_status {
    /// Outputs were built by this request.
    pub const BUILT: u64 = 0;
    /// Outputs were substituted from a binary cache.
    pub const SUBSTITUTED: u64 = 1;
    /// Outputs were already valid in the store.
    pub const ALREADY_VALID: u64 = 2;
    /// The builder failed (non-zero exit, missing outputs, signal).
    pub const PERMANENT_FAILURE: u64 = 3;
    /// The derivation inputs were rejected.
    pub const INPUT_REJECTED: u64 = 4;
    /// Outputs were rejected (e.g. fixed-output hash mismatch).
    pub const OUTPUT_REJECTED: u64 = 5;
    /// A transient failure (I/O, store) prevented the build.
    pub const TRANSIENT_FAILURE: u64 = 6;
    /// `build_timeout` or `max_silent_time` elapsed.
    pub const TIMED_OUT: u64 = 8;
    /// Miscellaneous failure (unsupported platform/feature, missing inputs, sandbox setup).
    pub const MISC_FAILURE: u64 = 9;
    /// The build log exceeded the configured limit.
    pub const LOG_LIMIT_EXCEEDED: u64 = 11;
}

/// Nix `BuildMode` discriminants carried in `BuildDerivationRequest.build_mode`.
pub mod build_mode {
    /// Normal build (fast path allowed).
    pub const NORMAL: u32 = 0;
    /// Repair: rebuild even when outputs look valid.
    pub const REPAIR: u32 = 1;
    /// Check: rebuild and compare (unsupported by this builder).
    pub const CHECK: u32 = 2;
}

/// `PATH` value Nix gives builders that do not set their own.
pub const DEFAULT_BUILDER_PATH: &str = "/path-not-set";
/// `HOME` value Nix gives builders.
pub const HOMELESS_SHELTER: &str = "/homeless-shelter";
/// Name of the rendered socket unit.
pub const GRPC_STORE_SOCKET_UNIT: &str = "mantle-grpc-store.socket";
/// Name of the rendered service unit.
pub const GRPC_STORE_SERVICE_UNIT: &str = "mantle-grpc-store.service";
/// First file descriptor passed by systemd socket activation (`SD_LISTEN_FDS_START`).
pub const SD_LISTEN_FDS_START: i32 = 3;

const DEFAULT_MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LOG_LINE_BYTES: usize = 64 * 1024;
const LOG_READ_CHUNK_BYTES: usize = 8 * 1024;
const MAX_OUTPUT_NAR_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_FLAT_OUTPUT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_INPUT_CLOSURE_PATHS: usize = 262_144;
const MAX_REFERENCE_SCAN_ENTRIES: usize = 1_000_000;
const REFERENCE_SCAN_CHUNK_BYTES: usize = 1024 * 1024;
const STORE_PATH_NAME_MAX_BYTES: usize = 211;
const NIX_HASH_PART_CHARS: usize = 32;
const LOG_DRAIN_AFTER_EXIT: Duration = Duration::from_secs(5);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);
const DEFAULT_QUORUM_PEER_TIMEOUT_SECS: u64 = 300;
const MAX_FETCH_NARS_DECOMPRESSED_BYTES: usize = 512 * 1024 * 1024;

/// How [`MantleBuildDerivationHook`] distributes builds across configured LAN/P2P gRPC peers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MeshOffloadMode {
    /// Execute locally only (unless `quorum_threshold >= 2` with configured peers, in which case
    /// local + peers run in parallel for quorum verification).
    #[default]
    LocalOnly,
    /// Prefer remote gRPC peers; fall back to local execution if peers are unreachable (under
    /// `quorum_threshold <= 1`), or run local + peers in parallel under `quorum_threshold >= 2`.
    Auto,
    /// Always dispatch to remote gRPC peers (never build locally).
    Always,
}

/// Configuration for LAN P2P peer offload and cryptographic bit-exact quorum admission.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QuorumMeshConfig {
    /// Remote `NixRemote` gRPC peer endpoints (e.g. `grpc://127.0.0.1:50051` or `http://...`).
    pub peers: Vec<String>,
    /// Minimum number of independent builders that must agree bit-for-bit before admission.
    pub quorum_threshold: usize,
    /// Whether builds run locally, offload to peers with local fallback, or strictly offload.
    pub offload_mode: MeshOffloadMode,
    /// When `true`, any output NAR hash divergence across builders fails closed with
    /// `OUTPUT_REJECTED`.
    pub require_bit_exact_quorum: bool,
    /// Per-peer RPC timeout in seconds (`0` disables timeout).
    pub peer_timeout_secs: u64,
}

impl Default for QuorumMeshConfig {
    fn default() -> Self {
        Self {
            peers: Vec::new(),
            quorum_threshold: 1,
            offload_mode: MeshOffloadMode::LocalOnly,
            require_bit_exact_quorum: true,
            peer_timeout_secs: DEFAULT_QUORUM_PEER_TIMEOUT_SECS,
        }
    }
}

/// Outcome reported by one builder participant (`"local"` or a remote peer URL) in a quorum build.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QuorumPeerVerdict {
    /// Participant identifier (`"local"` or the peer endpoint URL).
    pub peer: String,
    /// Nix `BuildResult::Status` discriminant reported by this participant.
    pub status: u32,
    /// Observed lowercase-hex SHA-256 NAR hashes keyed by output store path basename.
    pub output_nar_hashes: BTreeMap<String, String>,
    /// Optional diagnostic message on failure or transport error.
    pub error_msg: Option<String>,
}

/// Structured summary of a quorum-verified build decision.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QuorumVerificationReport {
    /// Required number of agreeing independent builders (`quorum_threshold`).
    pub required: usize,
    /// Largest number of independent builders that agreed bit-for-bit on all outputs.
    pub agreed: usize,
    /// Individual verdicts from every participating builder.
    pub verdicts: Vec<QuorumPeerVerdict>,
    /// Output store path basenames where two or more builders produced different NAR hashes.
    pub mismatched_outputs: Vec<String>,
}

/// How the builder process sees the logical store prefix.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BuildSandboxMode {
    /// `Direct` when the logical store prefix is a writable directory that matches
    /// `host_store_root` (or no host store is configured), otherwise `UserNamespaceOverlay`.
    #[default]
    Auto,
    /// Run the builder directly; outputs are written straight into the physical store prefix.
    Direct,
    /// Run the builder in an unprivileged user+mount namespace with an overlayfs mounted over
    /// the logical store prefix (`lowerdir=user_store_dir:host_store_root:store_prefix`), so
    /// inputs that only live in `user_store_dir` are visible and outputs land in a private
    /// upper directory.
    UserNamespaceOverlay,
}

/// One builder log line forwarded to an observer in real time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildLogEvent {
    /// Full `.drv` store path of the build that produced the line.
    pub drv_path: String,
    /// Raw line bytes without the trailing newline (need not be UTF-8).
    pub line: Vec<u8>,
}

/// Complete outcome of one `BuildDerivation` request.
#[derive(Clone, Debug)]
pub struct MantleBuildReport {
    /// Wire-encoded Nix build verdict.
    pub result: WireBuildResult,
    /// Exact output path infos keyed by full store path (empty on failure).
    pub outputs: Vec<WireValidPathInfo>,
    /// Builder log lines (stdout and stderr, merged in arrival order).
    pub log_lines: Vec<Vec<u8>>,
    /// Persisted log file, when `build_logs_dir` is configured and a builder ran.
    pub log_path: Option<PathBuf>,
    /// Structured quorum verification report when `quorum_threshold >= 2` ran.
    pub quorum_report: Option<QuorumVerificationReport>,
}

impl MantleBuildReport {
    /// Convert into the hook output streamed by `NixRemoteService::build_derivation`.
    #[must_use]
    pub fn into_hook_output(self, store_prefix: &str) -> BuildDerivationHookOutput {
        let prefix = format!("{}/", store_prefix.trim_end_matches('/'));
        let outputs = self
            .outputs
            .into_iter()
            .map(|vpi| {
                let base = vpi.path.strip_prefix(&prefix).unwrap_or(&vpi.path).to_string();
                (base, vpi.info)
            })
            .collect();
        BuildDerivationHookOutput {
            phases: Vec::new(),
            log_lines: self.log_lines,
            result: self.result,
            outputs,
        }
    }
}

/// Production derivation builder attached to `mantle store serve-grpc`.
pub struct MantleBuildDerivationHook {
    store: Arc<StoreHandle>,
    store_prefix: String,
    host_store_root: Option<PathBuf>,
    user_store_dir: PathBuf,
    substituters: Vec<String>,
    trusted_public_keys: Vec<String>,
    build_logs_dir: Option<PathBuf>,
    scratch_dir: Option<PathBuf>,
    sandbox_mode: BuildSandboxMode,
    builder_path: String,
    system: String,
    extra_platforms: Vec<String>,
    build_cores: usize,
    max_log_bytes: u64,
    log_observer: Option<mpsc::UnboundedSender<BuildLogEvent>>,
    quorum_mesh: QuorumMeshConfig,
    build_slots: Arc<Semaphore>,
    drv_locks: std::sync::Mutex<BTreeMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl std::fmt::Debug for MantleBuildDerivationHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MantleBuildDerivationHook")
            .field("store_prefix", &self.store_prefix)
            .field("host_store_root", &self.host_store_root)
            .field("user_store_dir", &self.user_store_dir)
            .field("substituters", &self.substituters)
            .field("build_logs_dir", &self.build_logs_dir)
            .field("sandbox_mode", &self.sandbox_mode)
            .field("system", &self.system)
            .field("quorum_mesh", &self.quorum_mesh)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FixedHashMode {
    Flat,
    Nar,
    Text,
}

#[derive(Clone, Debug)]
struct FixedOutput {
    mode: FixedHashMode,
    hash: NixHash,
}

impl FixedOutput {
    fn ca_hash(&self) -> Option<CAHash> {
        match self.mode {
            FixedHashMode::Flat => Some(CAHash::Flat(self.hash.clone())),
            FixedHashMode::Nar => Some(CAHash::Nar(self.hash.clone())),
            FixedHashMode::Text => match &self.hash {
                NixHash::Sha256(digest) => Some(CAHash::Text(*digest)),
                _ => None,
            },
        }
    }
}

#[derive(Clone, Debug)]
struct ResolvedOutput {
    name: String,
    path: StorePath<String>,
    abs: String,
    fixed: Option<FixedOutput>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BuildFailure {
    status: u64,
    message: String,
}

impl BuildFailure {
    fn new(status: u64, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn misc(message: impl Into<String>) -> Self {
        Self::new(build_status::MISC_FAILURE, message)
    }

    fn permanent(message: impl Into<String>) -> Self {
        Self::new(build_status::PERMANENT_FAILURE, message)
    }

    fn transient(message: impl Into<String>) -> Self {
        Self::new(build_status::TRANSIENT_FAILURE, message)
    }
}

enum OutputSpecError {
    Invalid(String),
    Unsupported(String),
}

struct BuilderRunContext<'a> {
    drv_abs: &'a str,
    drv: &'a WireBasicDerivation,
    env: &'a BTreeMap<String, String>,
    scratch: &'a ScratchDir,
    plan: &'a ExecPlan,
    request: &'a BuildDerivationHookRequest,
}

#[derive(Clone, Debug)]
enum ExecPlan {
    Direct {
        store_root: PathBuf,
    },
    Overlay {
        target: PathBuf,
        lowers: Vec<PathBuf>,
        materialize_root: PathBuf,
    },
}

impl ExecPlan {
    fn visible_location(&self, base: &str) -> Option<PathBuf> {
        let roots: Vec<&PathBuf> = match self {
            Self::Direct { store_root } => vec![store_root],
            Self::Overlay { lowers, .. } => lowers.iter().collect(),
        };
        roots
            .into_iter()
            .map(|root| root.join(base))
            .find(|candidate| fs::symlink_metadata(candidate).is_ok())
    }

    fn materialize_root(&self) -> &Path {
        match self {
            Self::Direct { store_root } => store_root,
            Self::Overlay { materialize_root, .. } => materialize_root,
        }
    }
}

struct ScratchDir {
    dir: Option<tempfile::TempDir>,
    top: PathBuf,
    upper: PathBuf,
    work: PathBuf,
}

struct StagedLocalBuild {
    plan: ExecPlan,
    closure: Vec<StorePath<String>>,
    scratch: ScratchDir,
    produced: Vec<PathBuf>,
    observed_nar_hashes: BTreeMap<String, String>,
}

impl ScratchDir {
    fn create(base: &Path, overlay: bool) -> io::Result<Self> {
        fs::create_dir_all(base)?;
        let dir = tempfile::Builder::new().prefix("mantle-grpc-build-").tempdir_in(base)?;
        let top = dir.path().join("build");
        let upper = dir.path().join("upper");
        let work = dir.path().join("work");
        fs::create_dir(&top)?;
        if overlay {
            fs::create_dir(&upper)?;
            fs::create_dir(&work)?;
        }
        Ok(Self {
            dir: Some(dir),
            top,
            upper,
            work,
        })
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            make_tree_writable(dir.path());
            let path = dir.path().to_path_buf();
            if let Err(err) = dir.close() {
                tracing::warn!("nix_grpc_builder: removing scratch dir {}: {err}", path.display());
            }
        }
    }
}

struct BuildLogSink<'a> {
    drv_path: String,
    lines: Vec<Vec<u8>>,
    bytes: u64,
    max_bytes: u64,
    file: Option<tokio::io::BufWriter<tokio::fs::File>>,
    path: Option<PathBuf>,
    observer: Option<&'a mpsc::UnboundedSender<BuildLogEvent>>,
}

impl<'a> BuildLogSink<'a> {
    async fn open(
        drv_path: String,
        drv_base: &str,
        logs_dir: Option<&Path>,
        max_bytes: u64,
        observer: Option<&'a mpsc::UnboundedSender<BuildLogEvent>>,
    ) -> Self {
        let mut file = None;
        let mut path = None;
        if let Some(dir) = logs_dir {
            let candidate = dir.join(format!("{drv_base}.log"));
            let opened = async {
                tokio::fs::create_dir_all(dir).await?;
                tokio::fs::File::create(&candidate).await
            }
            .await;
            match opened {
                Ok(handle) => {
                    file = Some(tokio::io::BufWriter::new(handle));
                    path = Some(candidate);
                }
                Err(err) => {
                    tracing::warn!("nix_grpc_builder: cannot persist build log {}: {err}", candidate.display());
                }
            }
        }
        Self {
            drv_path,
            lines: Vec::new(),
            bytes: 0,
            max_bytes,
            file,
            path,
            observer,
        }
    }

    /// Record one line; returns `false` once the log limit is exceeded.
    async fn push(&mut self, line: Vec<u8>) -> bool {
        let line_bytes = u64::try_from(line.len()).unwrap_or(u64::MAX).saturating_add(1);
        self.bytes = self.bytes.saturating_add(line_bytes);
        if self.bytes > self.max_bytes {
            return false;
        }
        if let Some(file) = self.file.as_mut() {
            let write = async {
                file.write_all(&line).await?;
                file.write_all(b"\n").await
            }
            .await;
            if let Err(err) = write {
                tracing::warn!("nix_grpc_builder: writing build log: {err}");
                self.file = None;
            }
        }
        if let Some(observer) = self.observer {
            let _ = observer.send(BuildLogEvent {
                drv_path: self.drv_path.clone(),
                line: line.clone(),
            });
        }
        self.lines.push(line);
        true
    }

    async fn finish(&mut self) {
        if let Some(mut file) = self.file.take()
            && let Err(err) = file.flush().await
        {
            tracing::warn!("nix_grpc_builder: flushing build log: {err}");
        }
    }
}

impl MantleBuildDerivationHook {
    /// Create a builder backed by `store`, using `store.store_dir()` as the logical store prefix
    /// and `user_store_dir` as the unprivileged fallback store for inputs and outputs.
    #[must_use]
    pub fn new(store: Arc<StoreHandle>, user_store_dir: impl Into<PathBuf>) -> Self {
        let store_prefix = store.store_dir().trim_end_matches('/').to_string();
        let cores = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
        Self {
            store,
            store_prefix,
            host_store_root: None,
            user_store_dir: user_store_dir.into(),
            substituters: Vec::new(),
            trusted_public_keys: Vec::new(),
            build_logs_dir: None,
            scratch_dir: None,
            sandbox_mode: BuildSandboxMode::Auto,
            builder_path: DEFAULT_BUILDER_PATH.to_string(),
            system: current_nix_system(),
            extra_platforms: Vec::new(),
            build_cores: cores,
            max_log_bytes: DEFAULT_MAX_LOG_BYTES,
            log_observer: None,
            quorum_mesh: QuorumMeshConfig::default(),
            build_slots: Arc::new(Semaphore::new(cores)),
            drv_locks: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// Create a builder that mirrors a `NixGrpcServerConfig` (store prefix, host store,
    /// substituters, trusted keys, and build logs directory).
    #[must_use]
    pub fn from_grpc_config(
        store: Arc<StoreHandle>,
        config: &NixGrpcServerConfig,
        user_store_dir: impl Into<PathBuf>,
    ) -> Self {
        Self::new(store, user_store_dir)
            .with_store_prefix(&config.store_dir)
            .with_host_store_root(config.host_store_root.clone())
            .with_substituters(config.substituters.clone())
            .with_trusted_public_keys(config.trusted_public_keys.clone())
            .with_build_logs_dir(config.build_logs_dir.clone())
    }

    /// Override the logical store prefix (defaults to `store.store_dir()`).
    #[must_use]
    pub fn with_store_prefix(mut self, store_prefix: &str) -> Self {
        self.store_prefix = store_prefix.trim_end_matches('/').to_string();
        self
    }

    /// Physical host store directory (e.g. `/nix/store`) used for input lookup and output export.
    #[must_use]
    pub fn with_host_store_root(mut self, host_store_root: Option<PathBuf>) -> Self {
        self.host_store_root = host_store_root;
        self
    }

    /// Binary cache URLs used for output substitution and missing-input delta pulls.
    #[must_use]
    pub fn with_substituters(mut self, substituters: Vec<String>) -> Self {
        self.substituters = substituters;
        self
    }

    /// Trusted Ed25519 public keys (`<name>:<base64>`) for substituter verification. When empty,
    /// unsigned substitutes are accepted (matching `NixRemoteService`).
    #[must_use]
    pub fn with_trusted_public_keys(mut self, keys: Vec<String>) -> Self {
        self.trusted_public_keys = keys;
        self
    }

    /// Directory receiving `<drv>.log` build logs (served back by `GetBuildLog`).
    #[must_use]
    pub fn with_build_logs_dir(mut self, build_logs_dir: Option<PathBuf>) -> Self {
        self.build_logs_dir = build_logs_dir;
        self
    }

    /// Parent directory for per-build scratch (`NIX_BUILD_TOP`, overlay upper/work dirs).
    #[must_use]
    pub fn with_scratch_dir(mut self, scratch_dir: Option<PathBuf>) -> Self {
        self.scratch_dir = scratch_dir;
        self
    }

    /// Select how the builder sees the store prefix.
    #[must_use]
    pub fn with_sandbox_mode(mut self, mode: BuildSandboxMode) -> Self {
        self.sandbox_mode = mode;
        self
    }

    /// Default builder `PATH` when the derivation does not set one.
    #[must_use]
    pub fn with_builder_path(mut self, path: impl Into<String>) -> Self {
        self.builder_path = path.into();
        self
    }

    /// Nix system double this builder executes natively (defaults to the host, e.g.
    /// `x86_64-linux`).
    #[must_use]
    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.system = system.into();
        self
    }

    /// Additional accepted platforms (e.g. `i686-linux`).
    #[must_use]
    pub fn with_extra_platforms(mut self, platforms: Vec<String>) -> Self {
        self.extra_platforms = platforms;
        self
    }

    /// Maximum concurrently executing builders (at least 1).
    #[must_use]
    pub fn with_max_concurrent_builds(mut self, jobs: usize) -> Self {
        self.build_slots = Arc::new(Semaphore::new(jobs.max(1)));
        self
    }

    /// `NIX_BUILD_CORES` advertised to builders.
    #[must_use]
    pub fn with_build_cores(mut self, cores: usize) -> Self {
        self.build_cores = cores;
        self
    }

    /// Maximum builder log bytes before the build fails with `LogLimitExceeded`.
    #[must_use]
    pub fn with_max_log_bytes(mut self, bytes: u64) -> Self {
        self.max_log_bytes = bytes.max(1);
        self
    }

    /// Forward every builder log line to `observer` as it is produced.
    #[must_use]
    pub fn with_log_observer(mut self, observer: mpsc::UnboundedSender<BuildLogEvent>) -> Self {
        self.log_observer = Some(observer);
        self
    }

    /// Configure LAN P2P peer offload and cryptographic bit-exact quorum admission.
    #[must_use]
    pub fn with_quorum_mesh(mut self, config: QuorumMeshConfig) -> Self {
        self.quorum_mesh = config;
        self
    }

    /// Active P2P quorum mesh configuration.
    #[must_use]
    pub fn quorum_mesh(&self) -> &QuorumMeshConfig {
        &self.quorum_mesh
    }

    /// Logical store prefix.
    #[must_use]
    pub fn store_prefix(&self) -> &str {
        &self.store_prefix
    }

    /// Unprivileged user store directory.
    #[must_use]
    pub fn user_store_dir(&self) -> &Path {
        &self.user_store_dir
    }

    /// Optional physical host store directory.
    #[must_use]
    pub fn host_store_root(&self) -> Option<&Path> {
        self.host_store_root.as_deref()
    }

    /// Execute one `BuildDerivation` request and return the full report.
    ///
    /// Returns `Err` only for malformed requests; build failures are encoded in the report.
    pub async fn realise(&self, request: &BuildDerivationHookRequest) -> Result<MantleBuildReport, Status> {
        let drv_sp = self.parse_store_path(&request.drv_path).map_err(Status::invalid_argument)?;
        if !drv_sp.name().ends_with(".drv") {
            return Err(Status::invalid_argument(format!("BuildDerivation drv_path '{drv_sp}' must end with '.drv'")));
        }
        let drv = if request.drv_wire_bytes.is_empty() {
            request.parsed_drv.clone()
        } else {
            parse_basic_derivation(&request.drv_wire_bytes).map_err(|err| {
                Status::invalid_argument(format!("invalid BasicDerivation wire payload for {drv_sp}: {err}"))
            })?
        };
        let outputs = match self.resolve_outputs(&drv) {
            Ok(outputs) => outputs,
            Err(OutputSpecError::Invalid(message)) => return Err(Status::invalid_argument(message)),
            Err(OutputSpecError::Unsupported(message)) => {
                return Ok(failure_report(BuildFailure::misc(message), Vec::new(), None, 0, 0));
            }
        };
        let drv_abs = self.abs(&drv_sp);

        let lock = self.drv_lock(&drv_abs);
        let _guard = lock.lock().await;

        match request.build_mode {
            build_mode::NORMAL => {
                if let Some(report) = self.try_fast_path(&drv_sp, &outputs).await {
                    return Ok(report);
                }
            }
            build_mode::REPAIR => {}
            other => {
                return Ok(failure_report(
                    BuildFailure::misc(format!(
                        "build mode {other} is not supported by the Mantle gRPC builder for '{drv_abs}'"
                    )),
                    Vec::new(),
                    None,
                    0,
                    0,
                ));
            }
        }

        let _permit = Arc::clone(&self.build_slots)
            .acquire_owned()
            .await
            .map_err(|_| Status::unavailable("Mantle gRPC builder is shutting down"))?;
        if self.quorum_mesh.quorum_threshold >= 2 {
            return Ok(self.build_with_quorum(request, &drv_sp, &drv, &outputs).await);
        }
        if self.quorum_mesh.offload_mode != MeshOffloadMode::LocalOnly && !self.quorum_mesh.peers.is_empty() {
            return Ok(self.build_with_remote_offload(request, &drv_sp, &drv, &outputs).await);
        }
        Ok(self.build(request, &drv_sp, &drv, &outputs).await)
    }

    // ── request parsing ──────────────────────────────────────────────────────────────────────

    fn parse_store_path(&self, raw: &str) -> Result<StorePath<String>, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty store path".to_string());
        }
        let parsed = if trimmed.starts_with('/') {
            StorePath::<String>::from_absolute_path_with_prefix(trimmed.as_bytes(), &self.store_prefix)
        } else {
            StorePath::<String>::from_bytes(trimmed.as_bytes())
        };
        parsed.map_err(|err| format!("invalid store path '{raw}' for store '{}': {err}", self.store_prefix))
    }

    fn abs(&self, sp: &StorePath<String>) -> String {
        format!("{}/{sp}", self.store_prefix)
    }

    fn resolve_outputs(&self, drv: &WireBasicDerivation) -> Result<Vec<ResolvedOutput>, OutputSpecError> {
        if drv.outputs.is_empty() {
            return Err(OutputSpecError::Invalid("derivation declares no outputs".to_string()));
        }
        let mut seen = BTreeSet::new();
        let mut resolved = Vec::with_capacity(drv.outputs.len());
        for out in &drv.outputs {
            if out.name.is_empty() || !seen.insert(out.name.clone()) {
                return Err(OutputSpecError::Invalid(format!("invalid or duplicate output name '{}'", out.name)));
            }
            if out.path.is_empty() {
                return Err(OutputSpecError::Unsupported(format!(
                    "output '{}' has no precomputed path (floating content-addressed derivations are not supported)",
                    out.name
                )));
            }
            let path = self.parse_store_path(&out.path).map_err(OutputSpecError::Invalid)?;
            let fixed = parse_fixed_output(&out.hash_algo, &out.hash).map_err(|message| {
                if out.hash.is_empty() {
                    OutputSpecError::Unsupported(message)
                } else {
                    OutputSpecError::Invalid(message)
                }
            })?;
            let abs = self.abs(&path);
            resolved.push(ResolvedOutput {
                name: out.name.clone(),
                path,
                abs,
                fixed,
            });
        }
        Ok(resolved)
    }

    fn drv_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.drv_locks.lock().unwrap_or_else(PoisonError::into_inner);
        map.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = map.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        let fresh = Arc::new(tokio::sync::Mutex::new(()));
        map.insert(key.to_string(), Arc::downgrade(&fresh));
        fresh
    }

    // ── store lookups ────────────────────────────────────────────────────────────────────────

    async fn lookup_registered(&self, sp: &StorePath<String>) -> Result<Option<PathInfo>, String> {
        self.store
            .pathinfo_service()
            .get(*sp.digest())
            .await
            .map(|found| found.filter(|pi| pi.store_path == *sp))
            .map_err(|err| format!("pathinfo lookup failed for {sp}: {err}"))
    }

    fn physical_candidate(&self, sp: &StorePath<String>) -> Option<PathBuf> {
        let base = sp.to_string();
        self.host_store_root
            .iter()
            .chain(std::iter::once(&self.user_store_dir))
            .map(|root| root.join(&base))
            .find(|candidate| fs::symlink_metadata(candidate).is_ok())
    }

    async fn substitute(&self, paths: &[StorePath<String>]) {
        if paths.is_empty() || self.substituters.is_empty() {
            return;
        }
        let mut trusted = Vec::with_capacity(self.trusted_public_keys.len());
        for raw in &self.trusted_public_keys {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            match VerifyingKey::parse(trimmed) {
                Ok(key) => trusted.push(key),
                Err(err) => {
                    tracing::warn!(
                        "nix_grpc_builder: invalid trusted public key '{trimmed}': {err}; skipping substitution"
                    );
                    return;
                }
            }
        }
        if trusted.is_empty() {
            tracing::warn!(
                "nix_grpc_builder: refusing substitution because trusted_public_keys is empty (fail-closed)"
            );
            return;
        }
        let options = MultiCachePullOptions {
            cache_urls: self.substituters.clone(),
            trusted_public_keys: trusted,
            auth: CacheAuthConfig::default(),
            trust_unsigned: false,
            store_prefix: self.store_prefix.clone(),
        };
        let mut client = match MultiCacheClient::preflight(&self.store, options).await {
            Ok(client) => client,
            Err(err) => {
                tracing::warn!("nix_grpc_builder: substituter preflight failed: {err}");
                return;
            }
        };
        if let Err(err) = client.import_paths(&self.store, paths).await {
            tracing::warn!("nix_grpc_builder: substitution failed: {err}");
        }
    }

    /// Ingest an on-disk store path that is not yet registered (host or user store).
    async fn adopt_physical(
        &self,
        sp: &StorePath<String>,
        physical: &Path,
        deriver: Option<&StorePath<String>>,
        fixed: Option<&FixedOutput>,
    ) -> Result<PathInfo, String> {
        if let Some(fixed) = fixed {
            verify_fixed_output(physical, fixed).await?;
        }
        let found = scan_prefixed_references_blocking(physical.to_path_buf(), self.store_prefix.clone()).await?;
        let mut references = BTreeSet::new();
        for candidate in found {
            if candidate == *sp
                || self.physical_candidate(&candidate).is_some()
                || matches!(self.lookup_registered(&candidate).await, Ok(Some(_)))
            {
                references.insert(candidate);
            }
        }
        let node = self.ingest_tree(physical, None).await?.0;
        self.register(sp, physical, node, references, deriver, fixed.and_then(FixedOutput::ca_hash)).await
    }

    async fn ingest_tree(
        &self,
        physical: &Path,
        scanner: Option<&ReferenceScanner<Vec<u8>>>,
    ) -> Result<(Node, Vec<bool>), String> {
        let node = snix_castore::import::fs::ingest_path(
            self.store.blob_service(),
            self.store.directory_service(),
            physical,
            scanner,
        )
        .await
        .map_err(|err| format!("ingesting '{}' into the castore: {err}", physical.display()))?;
        let matches = scanner.map(ReferenceScanner::matches).unwrap_or_default();
        Ok((node, matches))
    }

    async fn register(
        &self,
        sp: &StorePath<String>,
        physical: &Path,
        node: Node,
        references: BTreeSet<StorePath<String>>,
        deriver: Option<&StorePath<String>>,
        ca: Option<CAHash>,
    ) -> Result<PathInfo, String> {
        let (nar_sha256, nar_size) = self
            .store
            .recompute_nar_sha256(&node)
            .await
            .map_err(|err| format!("rendering castore NAR for {sp}: {err}"))?;
        let observation = crunch_nar::observe_path_blocking(
            physical.to_path_buf(),
            FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), MAX_OUTPUT_NAR_BYTES),
        )
        .await
        .map_err(|err| format!("hashing '{}' with crunch_nar: {err}", physical.display()))?;
        if observation.nar_size != nar_size || observation.digest.digest_as_bytes() != nar_sha256.as_slice() {
            return Err(format!(
                "NAR parity mismatch for {sp}: filesystem {} bytes sha256:{} vs castore {nar_size} bytes sha256:{}",
                observation.nar_size,
                data_encoding::HEXLOWER.encode(observation.digest.digest_as_bytes()),
                data_encoding::HEXLOWER.encode(&nar_sha256),
            ));
        }
        let path_info = PathInfo {
            store_path: sp.clone(),
            node,
            references: references.into_iter().collect(),
            nar_size,
            nar_sha256,
            signatures: Vec::new(),
            deriver: deriver.cloned(),
            ca,
        };
        self.store
            .pathinfo_service()
            .put(path_info.clone())
            .await
            .map_err(|err| format!("persisting PathInfo for {sp}: {err}"))?;
        Ok(path_info)
    }

    fn wire_info(&self, pi: &PathInfo, ultimate: bool) -> WireUnkeyedValidPathInfo {
        let deriver = pi.deriver.as_ref().map(|drv| self.abs(drv)).unwrap_or_default();
        let mut references: Vec<String> = pi.references.iter().map(|r| self.abs(r)).collect();
        references.sort();
        references.dedup();
        WireUnkeyedValidPathInfo {
            deriver,
            nar_hash_hex: data_encoding::HEXLOWER.encode(&pi.nar_sha256),
            references,
            registration_time: 0,
            nar_size: pi.nar_size,
            ultimate,
            sigs: pi.signatures.iter().map(ToString::to_string).collect(),
            ca: pi.ca.as_ref().map(CAHash::to_nix_nixbase32_string).unwrap_or_default(),
        }
    }

    fn success_report(
        &self,
        status: u64,
        outputs: &[ResolvedOutput],
        infos: &[PathInfo],
        log: Option<(Vec<Vec<u8>>, Option<PathBuf>)>,
        times: (u64, u64),
    ) -> MantleBuildReport {
        let built = status == build_status::BUILT;
        let built_outputs = outputs.iter().map(|o| (o.name.clone(), o.abs.clone())).collect();
        let wire_outputs = outputs
            .iter()
            .zip(infos)
            .map(|(out, pi)| WireValidPathInfo {
                path: out.abs.clone(),
                info: self.wire_info(pi, built),
            })
            .collect();
        let (log_lines, log_path) = log.unwrap_or_default();
        MantleBuildReport {
            result: WireBuildResult {
                status,
                error_msg: String::new(),
                times_built: u64::from(built),
                is_non_deterministic: false,
                start_time: times.0,
                stop_time: times.1,
                cpu_user_us: None,
                cpu_system_us: None,
                built_outputs,
            },
            outputs: wire_outputs,
            log_lines,
            log_path,
            quorum_report: None,
        }
    }

    // ── fast path ────────────────────────────────────────────────────────────────────────────

    async fn lookup_valid_output(&self, drv_sp: &StorePath<String>, out: &ResolvedOutput) -> Option<PathInfo> {
        match self.lookup_registered(&out.path).await {
            Ok(Some(pi)) => return Some(pi),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!("nix_grpc_builder: {err}");
                return None;
            }
        }
        let physical = self.physical_candidate(&out.path)?;
        match self.adopt_physical(&out.path, &physical, Some(drv_sp), out.fixed.as_ref()).await {
            Ok(pi) => Some(pi),
            Err(err) => {
                tracing::warn!("nix_grpc_builder: not adopting existing output {}: {err}", out.abs);
                None
            }
        }
    }

    async fn try_fast_path(&self, drv_sp: &StorePath<String>, outputs: &[ResolvedOutput]) -> Option<MantleBuildReport> {
        let start = unix_now();
        let mut infos: Vec<Option<PathInfo>> = Vec::with_capacity(outputs.len());
        for out in outputs {
            infos.push(self.lookup_valid_output(drv_sp, out).await);
        }
        let mut status = build_status::ALREADY_VALID;
        if infos.iter().any(Option::is_none) {
            if self.substituters.is_empty() {
                return None;
            }
            let missing: Vec<StorePath<String>> = outputs
                .iter()
                .zip(&infos)
                .filter(|(_, info)| info.is_none())
                .map(|(out, _)| out.path.clone())
                .collect();
            self.substitute(&missing).await;
            for (out, slot) in outputs.iter().zip(infos.iter_mut()) {
                if slot.is_none() {
                    *slot = self.lookup_registered(&out.path).await.ok().flatten();
                    slot.as_ref()?;
                }
            }
            status = build_status::SUBSTITUTED;
        }
        let infos: Vec<PathInfo> = infos.into_iter().flatten().collect();
        Some(self.success_report(status, outputs, &infos, None, (start, unix_now())))
    }

    // ── build path ───────────────────────────────────────────────────────────────────────────

    async fn build(
        &self,
        request: &BuildDerivationHookRequest,
        drv_sp: &StorePath<String>,
        drv: &WireBasicDerivation,
        outputs: &[ResolvedOutput],
    ) -> MantleBuildReport {
        let start = unix_now();
        let drv_abs = self.abs(drv_sp);
        let mut log = BuildLogSink::open(
            drv_abs.clone(),
            &drv_sp.to_string(),
            self.build_logs_dir.as_deref(),
            self.max_log_bytes,
            self.log_observer.as_ref(),
        )
        .await;
        let outcome = self.build_inner(request, drv_sp, drv, outputs, &mut log).await;
        log.finish().await;
        let stop = unix_now();
        let lines = std::mem::take(&mut log.lines);
        let log_path = log.path.clone();
        match outcome {
            Ok(infos) => {
                self.success_report(build_status::BUILT, outputs, &infos, Some((lines, log_path)), (start, stop))
            }
            Err(failure) => failure_report(failure, lines, log_path, start, stop),
        }
    }

    async fn build_inner(
        &self,
        request: &BuildDerivationHookRequest,
        drv_sp: &StorePath<String>,
        drv: &WireBasicDerivation,
        outputs: &[ResolvedOutput],
        log: &mut BuildLogSink<'_>,
    ) -> Result<Vec<PathInfo>, BuildFailure> {
        let staged = self.stage_local_build(request, drv_sp, drv, outputs, log).await?;
        self.commit_staged_local_build(drv_sp, outputs, staged).await
    }

    /// Execute the local builder and verify/hash its outputs without yet admitting them into
    /// `self.store` or exporting overlay outputs to disk. Used by quorum admission so poisoned or
    /// divergent local outputs are never registered before peer agreement succeeds.
    async fn stage_local_build(
        &self,
        request: &BuildDerivationHookRequest,
        drv_sp: &StorePath<String>,
        drv: &WireBasicDerivation,
        outputs: &[ResolvedOutput],
        log: &mut BuildLogSink<'_>,
    ) -> Result<StagedLocalBuild, BuildFailure> {
        let drv_abs = self.abs(drv_sp);
        self.check_platform(drv, &drv_abs)?;
        if drv.env.contains_key("__json") {
            return Err(BuildFailure::misc(format!(
                "'{drv_abs}' uses __structuredAttrs, which the Mantle gRPC builder does not support yet"
            )));
        }
        if drv.builder.starts_with("builtin:") {
            return Err(BuildFailure::misc(format!(
                "'{drv_abs}' uses builtin builder '{}', which the Mantle gRPC builder does not support",
                drv.builder
            )));
        }
        let plan = self.resolve_exec_plan(drv)?;
        let closure = self.ensure_inputs(drv, &plan).await?;
        let scratch_base = self.scratch_dir.clone().unwrap_or_else(std::env::temp_dir);
        let scratch = ScratchDir::create(&scratch_base, matches!(plan, ExecPlan::Overlay { .. })).map_err(|err| {
            BuildFailure::transient(format!("creating build scratch under '{}': {err}", scratch_base.display()))
        })?;

        if let ExecPlan::Direct { store_root } = &plan {
            for out in outputs {
                let existing = store_root.join(out.path.to_string());
                if fs::symlink_metadata(&existing).is_ok() {
                    remove_path_any(&existing).map_err(|err| {
                        BuildFailure::transient(format!("removing stale output '{}': {err}", existing.display()))
                    })?;
                }
            }
        }

        let env = self
            .builder_env(drv, outputs, &scratch.top)
            .map_err(|err| BuildFailure::transient(format!("preparing builder environment for '{drv_abs}': {err}")))?;
        let run = self
            .run_builder(
                BuilderRunContext {
                    drv_abs: &drv_abs,
                    drv,
                    env: &env,
                    scratch: &scratch,
                    plan: &plan,
                    request,
                },
                log,
            )
            .await
            .and_then(|()| self.collect_outputs(drv_sp, outputs, &closure, &plan, &scratch));
        let produced = match run {
            Ok(collected) => collected,
            Err(failure) => {
                self.cleanup_direct_outputs(&plan, outputs);
                return Err(failure);
            }
        };

        let mut observed_nar_hashes = BTreeMap::new();
        for (out, location) in outputs.iter().zip(&produced) {
            if let Some(fixed) = &out.fixed
                && let Err(err) = verify_fixed_output(location, fixed).await
            {
                self.cleanup_direct_outputs(&plan, outputs);
                return Err(BuildFailure::new(
                    build_status::OUTPUT_REJECTED,
                    format!("fixed-output derivation '{drv_abs}' output '{}': {err}", out.name),
                ));
            }
            let observation = match crunch_nar::observe_path_blocking(
                location.clone(),
                FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), MAX_OUTPUT_NAR_BYTES),
            )
            .await
            {
                Ok(obs) => obs,
                Err(err) => {
                    self.cleanup_direct_outputs(&plan, outputs);
                    return Err(BuildFailure::transient(format!(
                        "hashing '{}' with crunch_nar: {err}",
                        location.display()
                    )));
                }
            };
            let nar_hash_hex = data_encoding::HEXLOWER.encode(observation.digest.digest_as_bytes());
            observed_nar_hashes.insert(out.path.to_string(), nar_hash_hex);
        }

        Ok(StagedLocalBuild {
            plan,
            closure,
            scratch,
            produced,
            observed_nar_hashes,
        })
    }

    async fn commit_staged_local_build(
        &self,
        drv_sp: &StorePath<String>,
        outputs: &[ResolvedOutput],
        staged: StagedLocalBuild,
    ) -> Result<Vec<PathInfo>, BuildFailure> {
        let StagedLocalBuild {
            plan,
            closure,
            scratch: _scratch,
            produced,
            observed_nar_hashes: _,
        } = staged;
        match self.finish_outputs(drv_sp, outputs, &closure, &plan, produced).await {
            Ok(infos) => Ok(infos),
            Err(failure) => {
                self.cleanup_direct_outputs(&plan, outputs);
                Err(failure)
            }
        }
    }

    // ── P2P mesh offload & bit-exact quorum admission ────────────────────────────────────────

    async fn build_with_remote_offload(
        &self,
        request: &BuildDerivationHookRequest,
        drv_sp: &StorePath<String>,
        drv: &WireBasicDerivation,
        outputs: &[ResolvedOutput],
    ) -> MantleBuildReport {
        let start = unix_now();
        let drv_abs = self.abs(drv_sp);
        let timeout = Duration::from_secs(self.quorum_mesh.peer_timeout_secs);
        let mut peer_errors = Vec::new();

        for peer in &self.quorum_mesh.peers {
            match dispatch_build_to_grpc_peer(peer, request, timeout).await {
                Ok((wire_result, wire_outputs)) if is_success_build_status(wire_result.status) => {
                    if let Err(err) = fetch_outputs_from_grpc_peer(
                        peer,
                        &self.store,
                        self.host_store_root.as_deref(),
                        &self.user_store_dir,
                        &wire_outputs,
                    )
                    .await
                    {
                        tracing::warn!("nix_grpc_builder: FetchNars from peer '{peer}' failed for '{drv_abs}': {err}");
                        peer_errors.push(format!("{peer}: FetchNars failed: {err}"));
                        continue;
                    }
                    match self.lookup_all_registered_outputs(outputs).await {
                        Ok(infos) => {
                            return self.success_report(wire_result.status, outputs, &infos, None, (start, unix_now()));
                        }
                        Err(err) => {
                            peer_errors.push(format!("{peer}: post-fetch store lookup failed: {err}"));
                        }
                    }
                }
                Ok((wire_result, _)) => {
                    peer_errors.push(format!("{peer}: status={} ({})", wire_result.status, wire_result.error_msg));
                }
                Err(err) => {
                    tracing::warn!("nix_grpc_builder: remote offload to '{peer}' failed for '{drv_abs}': {err}");
                    peer_errors.push(format!("{peer}: {err}"));
                }
            }
        }

        if self.quorum_mesh.offload_mode == MeshOffloadMode::Auto {
            tracing::info!(
                "nix_grpc_builder: all remote peers unavailable for '{drv_abs}'; falling back to local build"
            );
            return self.build(request, drv_sp, drv, outputs).await;
        }

        failure_report(
            BuildFailure::transient(format!(
                "remote gRPC offload failed for '{drv_abs}' across all configured peers: {}",
                peer_errors.join("; ")
            )),
            Vec::new(),
            None,
            start,
            unix_now(),
        )
    }

    async fn build_with_quorum(
        &self,
        request: &BuildDerivationHookRequest,
        drv_sp: &StorePath<String>,
        drv: &WireBasicDerivation,
        outputs: &[ResolvedOutput],
    ) -> MantleBuildReport {
        let start = unix_now();
        let drv_abs = self.abs(drv_sp);
        let required = self.quorum_mesh.quorum_threshold;
        let run_local = self.quorum_mesh.offload_mode != MeshOffloadMode::Always;
        let available_builders = usize::from(run_local) + self.quorum_mesh.peers.len();
        if available_builders < required {
            let report = QuorumVerificationReport {
                required,
                agreed: 0,
                verdicts: Vec::new(),
                mismatched_outputs: Vec::new(),
            };
            let mut failed = failure_report(
                BuildFailure::new(
                    build_status::OUTPUT_REJECTED,
                    format!(
                        "quorum build for '{drv_abs}' requires {required} independent builders, but only {available_builders} configured"
                    ),
                ),
                Vec::new(),
                None,
                start,
                unix_now(),
            );
            failed.quorum_report = Some(report);
            return failed;
        }

        let timeout = Duration::from_secs(self.quorum_mesh.peer_timeout_secs);
        let declared_basenames: Vec<String> = outputs.iter().map(|o| o.path.to_string()).collect();

        let mut log = BuildLogSink::open(
            drv_abs.clone(),
            &drv_sp.to_string(),
            self.build_logs_dir.as_deref(),
            self.max_log_bytes,
            self.log_observer.as_ref(),
        )
        .await;

        let local_fut = async {
            if run_local {
                Some(self.stage_local_build(request, drv_sp, drv, outputs, &mut log).await)
            } else {
                None
            }
        };
        let remote_futs = futures::future::join_all(self.quorum_mesh.peers.iter().map(|peer| async move {
            let res = dispatch_build_to_grpc_peer(peer, request, timeout).await;
            (peer.clone(), res)
        }));

        let (local_outcome, remote_outcomes) = tokio::join!(local_fut, remote_futs);
        log.finish().await;
        let log_lines = std::mem::take(&mut log.lines);
        let log_path = log.path.clone();

        let mut verdicts = Vec::with_capacity(available_builders);
        let mut staged_local: Option<StagedLocalBuild> = None;
        let mut remote_outputs_by_peer: BTreeMap<String, Vec<WireValidPathInfo>> = BTreeMap::new();

        if let Some(local_res) = local_outcome {
            match local_res {
                Ok(staged) => {
                    verdicts.push(QuorumPeerVerdict {
                        peer: "local".to_string(),
                        status: u32::try_from(build_status::BUILT).unwrap_or(0),
                        output_nar_hashes: staged.observed_nar_hashes.clone(),
                        error_msg: None,
                    });
                    staged_local = Some(staged);
                }
                Err(failure) => {
                    verdicts.push(QuorumPeerVerdict {
                        peer: "local".to_string(),
                        status: u32::try_from(failure.status).unwrap_or(u32::MAX),
                        output_nar_hashes: BTreeMap::new(),
                        error_msg: Some(failure.message),
                    });
                }
            }
        }

        for (peer, remote_res) in remote_outcomes {
            match remote_res {
                Ok((wire_result, wire_outputs)) => {
                    let mut hashes = BTreeMap::new();
                    if is_success_build_status(wire_result.status) {
                        for vpi in &wire_outputs {
                            let base = normalize_output_basename(&vpi.path, &self.store_prefix);
                            hashes.insert(base, vpi.info.nar_hash_hex.to_ascii_lowercase());
                        }
                        remote_outputs_by_peer.insert(peer.clone(), wire_outputs);
                    }
                    verdicts.push(QuorumPeerVerdict {
                        peer,
                        status: u32::try_from(wire_result.status).unwrap_or(u32::MAX),
                        output_nar_hashes: hashes,
                        error_msg: (!wire_result.error_msg.is_empty()).then_some(wire_result.error_msg),
                    });
                }
                Err(err) => {
                    verdicts.push(QuorumPeerVerdict {
                        peer,
                        status: u32::try_from(build_status::TRANSIENT_FAILURE).unwrap_or(6),
                        output_nar_hashes: BTreeMap::new(),
                        error_msg: Some(err),
                    });
                }
            }
        }

        let (quorum_report, agreeing_peers) = evaluate_quorum_verdicts(required, &declared_basenames, verdicts);
        let has_divergence = !quorum_report.mismatched_outputs.is_empty();
        let quorum_passed =
            quorum_report.agreed >= required && (!self.quorum_mesh.require_bit_exact_quorum || !has_divergence);

        if !quorum_passed {
            if let Some(staged) = staged_local {
                self.cleanup_direct_outputs(&staged.plan, outputs);
                drop(staged);
            }
            let message = format_quorum_rejection(&drv_abs, &quorum_report);
            let mut failed = failure_report(
                BuildFailure::new(build_status::OUTPUT_REJECTED, message),
                log_lines,
                log_path,
                start,
                unix_now(),
            );
            failed.quorum_report = Some(quorum_report);
            return failed;
        }

        if agreeing_peers.iter().any(|p| p == "local")
            && let Some(staged) = staged_local
        {
            return match self.commit_staged_local_build(drv_sp, outputs, staged).await {
                Ok(infos) => {
                    let mut ok = self.success_report(
                        build_status::BUILT,
                        outputs,
                        &infos,
                        Some((log_lines, log_path)),
                        (start, unix_now()),
                    );
                    ok.quorum_report = Some(quorum_report);
                    ok
                }
                Err(failure) => {
                    let mut failed = failure_report(failure, log_lines, log_path, start, unix_now());
                    failed.quorum_report = Some(quorum_report);
                    failed
                }
            };
        }

        // Discard any non-agreeing staged local output before fetching from an agreeing peer.
        if let Some(staged) = staged_local {
            self.cleanup_direct_outputs(&staged.plan, outputs);
            drop(staged);
        }

        let mut fetch_errors = Vec::new();
        for peer in &agreeing_peers {
            let Some(wire_outputs) = remote_outputs_by_peer.get(peer) else {
                continue;
            };
            match fetch_outputs_from_grpc_peer(
                peer,
                &self.store,
                self.host_store_root.as_deref(),
                &self.user_store_dir,
                wire_outputs,
            )
            .await
            {
                Ok(()) => match self.lookup_all_registered_outputs(outputs).await {
                    Ok(infos) => {
                        let mut ok = self.success_report(
                            build_status::BUILT,
                            outputs,
                            &infos,
                            Some((log_lines, log_path)),
                            (start, unix_now()),
                        );
                        ok.quorum_report = Some(quorum_report);
                        return ok;
                    }
                    Err(err) => fetch_errors.push(format!("{peer}: post-fetch lookup failed: {err}")),
                },
                Err(err) => fetch_errors.push(format!("{peer}: {err}")),
            }
        }

        let mut failed = failure_report(
            BuildFailure::transient(format!(
                "quorum agreed for '{drv_abs}' ({}/{required}) but fetching outputs failed: {}",
                quorum_report.agreed,
                fetch_errors.join("; ")
            )),
            log_lines,
            log_path,
            start,
            unix_now(),
        );
        failed.quorum_report = Some(quorum_report);
        failed
    }

    async fn lookup_all_registered_outputs(&self, outputs: &[ResolvedOutput]) -> Result<Vec<PathInfo>, String> {
        let mut infos = Vec::with_capacity(outputs.len());
        for out in outputs {
            let Some(pi) = self.lookup_registered(&out.path).await? else {
                return Err(format!("output '{}' missing from local store after remote fetch", out.abs));
            };
            infos.push(pi);
        }
        Ok(infos)
    }

    fn check_platform(&self, drv: &WireBasicDerivation, drv_abs: &str) -> Result<(), BuildFailure> {
        if drv.platform == self.system || drv.platform == "builtin" || self.extra_platforms.contains(&drv.platform) {
            return Ok(());
        }
        Err(BuildFailure::misc(format!(
            "a '{}' system is required to build '{drv_abs}', but this Mantle builder is '{}'",
            drv.platform, self.system
        )))
    }

    fn resolve_exec_plan(&self, drv: &WireBasicDerivation) -> Result<ExecPlan, BuildFailure> {
        let prefix = PathBuf::from(&self.store_prefix);
        let host_matches = self.host_store_root.as_ref().is_none_or(|host| same_dir(host, &prefix));
        let direct_ok = prefix.is_dir() && host_matches && dir_writable(&prefix);
        let input_in_user_store = self.any_input_only_in_user_store(drv, &prefix);
        match self.sandbox_mode {
            BuildSandboxMode::Direct if direct_ok => Ok(ExecPlan::Direct { store_root: prefix }),
            BuildSandboxMode::Direct => Err(BuildFailure::misc(format!(
                "Direct sandbox mode requires '{}' to be a writable directory matching host_store_root",
                self.store_prefix
            ))),
            BuildSandboxMode::Auto if direct_ok && !(cfg!(target_os = "linux") && input_in_user_store) => {
                Ok(ExecPlan::Direct { store_root: prefix })
            }
            BuildSandboxMode::Auto | BuildSandboxMode::UserNamespaceOverlay => self.overlay_plan(&prefix),
        }
    }

    fn any_input_only_in_user_store(&self, drv: &WireBasicDerivation, prefix: &Path) -> bool {
        if same_dir(&self.user_store_dir, prefix) || !self.user_store_dir.is_dir() {
            return false;
        }
        drv.input_srcs.iter().any(|raw| {
            let Ok(sp) = self.parse_store_path(raw) else {
                return false;
            };
            let base = sp.to_string();
            fs::symlink_metadata(prefix.join(&base)).is_err()
                && fs::symlink_metadata(self.user_store_dir.join(&base)).is_ok()
        })
    }

    fn overlay_plan(&self, target: &Path) -> Result<ExecPlan, BuildFailure> {
        if !cfg!(target_os = "linux") {
            return Err(BuildFailure::misc("unprivileged overlayfs builds are only supported on Linux"));
        }
        if !target.is_dir() {
            return Err(BuildFailure::misc(format!(
                "store prefix '{}' does not exist as a directory, so it cannot be overlay-mounted for an unprivileged build",
                target.display()
            )));
        }
        fs::create_dir_all(&self.user_store_dir).map_err(|err| {
            BuildFailure::transient(format!("creating user store '{}': {err}", self.user_store_dir.display()))
        })?;
        let canonical_target = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        let user_store = fs::canonicalize(&self.user_store_dir).unwrap_or_else(|_| self.user_store_dir.clone());
        let mut lowers = vec![user_store.clone()];
        let mut materialize_root = user_store;
        if let Some(host) = &self.host_store_root
            && host.is_dir()
        {
            let canonical_host = fs::canonicalize(host).unwrap_or_else(|_| host.clone());
            if dir_writable(&canonical_host) {
                materialize_root = canonical_host.clone();
            }
            if canonical_host != canonical_target && !lowers.contains(&canonical_host) {
                lowers.push(canonical_host);
            }
        }
        if !lowers.contains(&canonical_target) {
            lowers.push(canonical_target);
        }
        for dir in &lowers {
            let text = dir.to_string_lossy();
            if text.contains([',', ':', '\0']) {
                return Err(BuildFailure::misc(format!(
                    "overlay lower directory '{}' contains characters not allowed in overlayfs options",
                    dir.display()
                )));
            }
        }
        Ok(ExecPlan::Overlay {
            target: target.to_path_buf(),
            lowers,
            materialize_root,
        })
    }

    async fn ensure_inputs(
        &self,
        drv: &WireBasicDerivation,
        plan: &ExecPlan,
    ) -> Result<Vec<StorePath<String>>, BuildFailure> {
        let mut queue = VecDeque::with_capacity(drv.input_srcs.len());
        for raw in &drv.input_srcs {
            let sp = self.parse_store_path(raw).map_err(|err| BuildFailure::new(build_status::INPUT_REJECTED, err))?;
            queue.push_back(sp);
        }
        let mut seen: BTreeSet<StorePath<String>> = BTreeSet::new();
        let mut closure = Vec::new();
        let mut unresolved: Vec<StorePath<String>> = Vec::new();
        for attempt in 0..2 {
            while let Some(sp) = queue.pop_front() {
                if !seen.insert(sp.clone()) {
                    continue;
                }
                if seen.len() > MAX_INPUT_CLOSURE_PATHS {
                    return Err(BuildFailure::misc(format!("input closure exceeds {MAX_INPUT_CLOSURE_PATHS} paths")));
                }
                let mut registered = self.lookup_registered(&sp).await.map_err(BuildFailure::transient)?;
                let base = sp.to_string();
                if plan.visible_location(&base).is_none() {
                    if registered.is_none()
                        && let Some(physical) = self.physical_candidate(&sp)
                    {
                        registered = Some(
                            self.adopt_physical(&sp, &physical, None, None).await.map_err(BuildFailure::transient)?,
                        );
                    }
                    let Some(pi) = registered.as_ref() else {
                        unresolved.push(sp);
                        continue;
                    };
                    self.materialize(pi, plan.materialize_root()).await?;
                }
                if let Some(pi) = registered {
                    queue.extend(pi.references.iter().filter(|r| !seen.contains(*r)).cloned());
                }
                closure.push(sp);
            }
            if unresolved.is_empty() || attempt > 0 || self.substituters.is_empty() {
                break;
            }
            self.substitute(&unresolved).await;
            for sp in unresolved.drain(..) {
                seen.remove(&sp);
                queue.push_back(sp);
            }
        }
        if !unresolved.is_empty() {
            let missing: Vec<String> = unresolved.iter().map(|sp| self.abs(sp)).collect();
            return Err(BuildFailure::misc(format!(
                "missing derivation inputs (not in the Mantle store, host store, user store, or substituters): {}",
                missing.join(", ")
            )));
        }
        Ok(closure)
    }

    async fn materialize(&self, pi: &PathInfo, root: &Path) -> Result<(), BuildFailure> {
        let dest = root.join(pi.store_path.to_string());
        if fs::symlink_metadata(&dest).is_ok() {
            return Ok(());
        }
        fs::create_dir_all(root)
            .map_err(|err| BuildFailure::transient(format!("creating store dir '{}': {err}", root.display())))?;
        let dest_str = dest.to_string_lossy().into_owned();
        let bs = self.store.blob_service();
        let ds = self.store.directory_service();
        if let Err(err) = export_castore_to_disk(&pi.node, &dest_str, &bs, &ds).await {
            let _ = remove_path_any(&dest);
            return Err(BuildFailure::transient(format!(
                "materialising {} into '{}': {err}",
                pi.store_path,
                root.display()
            )));
        }
        Ok(())
    }

    fn builder_env(
        &self,
        drv: &WireBasicDerivation,
        outputs: &[ResolvedOutput],
        top: &Path,
    ) -> io::Result<BTreeMap<String, String>> {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), self.builder_path.clone());
        env.insert("HOME".to_string(), HOMELESS_SHELTER.to_string());
        env.insert("NIX_STORE".to_string(), self.store_prefix.clone());
        env.insert("NIX_BUILD_CORES".to_string(), self.build_cores.to_string());

        let pass_as_file: BTreeSet<&str> =
            drv.env.get("passAsFile").map(|v| v.split_whitespace().collect()).unwrap_or_default();
        let top_str = top.to_string_lossy().into_owned();
        for (key, value) in &drv.env {
            if pass_as_file.contains(key.as_str()) {
                let digest: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(key.as_bytes()).into();
                let file_name = format!(".attr-{}", nixbase32::encode(&digest));
                fs::write(top.join(&file_name), value.as_bytes())?;
                env.insert(format!("{key}Path"), format!("{top_str}/{file_name}"));
            } else {
                env.insert(key.clone(), value.clone());
            }
        }
        for out in outputs {
            env.insert(out.name.clone(), out.abs.clone());
        }
        for key in ["NIX_BUILD_TOP", "TMPDIR", "TEMPDIR", "TMP", "TEMP", "PWD"] {
            env.insert(key.to_string(), top_str.clone());
        }
        env.insert("NIX_LOG_FD".to_string(), "2".to_string());
        env.insert("TERM".to_string(), "xterm-256color".to_string());
        Ok(env)
    }

    async fn run_builder(&self, ctx: BuilderRunContext<'_>, log: &mut BuildLogSink<'_>) -> Result<(), BuildFailure> {
        let BuilderRunContext {
            drv_abs,
            drv,
            env,
            scratch,
            plan,
            request,
        } = ctx;
        let mut cmd = tokio::process::Command::new(&drv.builder);
        cmd.args(&drv.args)
            .env_clear()
            .envs(env)
            .current_dir(&scratch.top)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        if let ExecPlan::Overlay { target, lowers, .. } = plan {
            install_overlay_pre_exec(&mut cmd, target, lowers, &scratch.upper, &scratch.work)?;
        }
        let mut child = cmd
            .spawn()
            .map_err(|err| BuildFailure::misc(format!("executing builder '{}' for '{drv_abs}': {err}", drv.builder)))?;
        let pgid = child.id();

        let (line_tx, mut line_rx) = mpsc::channel::<Vec<u8>>(256);
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(pump_lines(stdout, line_tx.clone()));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(pump_lines(stderr, line_tx.clone()));
        }
        drop(line_tx);

        let overall_deadline =
            (request.build_timeout > 0).then(|| Instant::now() + Duration::from_secs(request.build_timeout));
        let silent_window = (request.max_silent_time > 0).then(|| Duration::from_secs(request.max_silent_time));
        let mut silent_deadline = silent_window.map(|window| Instant::now() + window);
        let mut lines_open = true;
        let mut verdict: Option<BuildFailure> = None;

        let exit_status: Option<ExitStatus> = loop {
            tokio::select! {
                line = line_rx.recv(), if lines_open => match line {
                    Some(line) => {
                        if let Some(window) = silent_window {
                            silent_deadline = Some(Instant::now() + window);
                        }
                        if !log.push(line).await {
                            verdict = Some(BuildFailure::new(
                                build_status::LOG_LIMIT_EXCEEDED,
                                format!("builder for '{drv_abs}' exceeded the maximum log size of {} bytes", self.max_log_bytes),
                            ));
                            break None;
                        }
                    }
                    None => lines_open = false,
                },
                status = child.wait() => match status {
                    Ok(status) => break Some(status),
                    Err(err) => {
                        verdict = Some(BuildFailure::transient(format!("waiting for builder of '{drv_abs}': {err}")));
                        break None;
                    }
                },
                () = sleep_until_opt(overall_deadline) => {
                    verdict = Some(BuildFailure::new(
                        build_status::TIMED_OUT,
                        format!("building of '{drv_abs}' timed out after {} seconds", request.build_timeout),
                    ));
                    break None;
                },
                () = sleep_until_opt(silent_deadline) => {
                    verdict = Some(BuildFailure::new(
                        build_status::TIMED_OUT,
                        format!("'{drv_abs}' timed out after {} seconds of silence", request.max_silent_time),
                    ));
                    break None;
                },
            }
        };

        // Reap the whole builder process group (stragglers keep pipes open otherwise).
        kill_process_group(pgid);
        if exit_status.is_none() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        if verdict.is_none() && lines_open {
            let drain_deadline = Instant::now() + LOG_DRAIN_AFTER_EXIT;
            while let Ok(Some(line)) = tokio::time::timeout_at(drain_deadline, line_rx.recv()).await {
                if !log.push(line).await {
                    verdict = Some(BuildFailure::new(
                        build_status::LOG_LIMIT_EXCEEDED,
                        format!(
                            "builder for '{drv_abs}' exceeded the maximum log size of {} bytes",
                            self.max_log_bytes
                        ),
                    ));
                    break;
                }
            }
        }
        if let Some(failure) = verdict {
            return Err(failure);
        }
        match exit_status {
            Some(status) if status.success() => Ok(()),
            Some(status) => Err(BuildFailure::permanent(describe_exit(drv_abs, status))),
            None => Err(BuildFailure::transient(format!("builder for '{drv_abs}' ended without an exit status"))),
        }
    }

    fn collect_outputs(
        &self,
        drv_sp: &StorePath<String>,
        outputs: &[ResolvedOutput],
        _closure: &[StorePath<String>],
        plan: &ExecPlan,
        scratch: &ScratchDir,
    ) -> Result<Vec<PathBuf>, BuildFailure> {
        let drv_abs = self.abs(drv_sp);
        let mut produced = Vec::with_capacity(outputs.len());
        for out in outputs {
            let base = out.path.to_string();
            let location = match plan {
                ExecPlan::Direct { store_root } => store_root.join(&base),
                ExecPlan::Overlay { .. } => scratch.upper.join(&base),
            };
            if fs::symlink_metadata(&location).is_err() {
                return Err(BuildFailure::permanent(format!(
                    "builder for '{drv_abs}' failed to produce output path for output '{}' at '{}'",
                    out.name, out.abs
                )));
            }
            produced.push(location);
        }
        Ok(produced)
    }

    async fn finish_outputs(
        &self,
        drv_sp: &StorePath<String>,
        outputs: &[ResolvedOutput],
        closure: &[StorePath<String>],
        plan: &ExecPlan,
        produced: Vec<PathBuf>,
    ) -> Result<Vec<PathInfo>, BuildFailure> {
        let drv_abs = self.abs(drv_sp);
        for (out, location) in outputs.iter().zip(&produced) {
            if let Some(fixed) = &out.fixed {
                verify_fixed_output(location, fixed).await.map_err(|err| {
                    BuildFailure::new(
                        build_status::OUTPUT_REJECTED,
                        format!("fixed-output derivation '{drv_abs}' output '{}': {err}", out.name),
                    )
                })?;
            }
        }

        let mut candidates: Vec<StorePath<String>> = closure.to_vec();
        candidates.extend(outputs.iter().map(|o| o.path.clone()));
        candidates.sort();
        candidates.dedup();
        let patterns: Vec<Vec<u8>> = candidates.iter().map(|sp| nixbase32::encode(sp.digest()).into_bytes()).collect();
        let output_paths: BTreeSet<StorePath<String>> = outputs.iter().map(|o| o.path.clone()).collect();
        let closure_set: BTreeSet<&StorePath<String>> = closure.iter().collect();

        let mut infos = Vec::with_capacity(outputs.len());
        for (out, location) in outputs.iter().zip(&produced) {
            let scanner = ReferenceScanner::new(patterns.clone());
            let (node, matches) = self.ingest_tree(location, Some(&scanner)).await.map_err(BuildFailure::transient)?;
            let mut references: BTreeSet<StorePath<String>> =
                candidates.iter().zip(matches).filter(|(_, hit)| *hit).map(|(sp, _)| sp.clone()).collect();
            let textual = scan_prefixed_references_blocking(location.clone(), self.store_prefix.clone())
                .await
                .map_err(BuildFailure::transient)?;
            for candidate in textual {
                if references.contains(&candidate) {
                    continue;
                }
                let valid = output_paths.contains(&candidate)
                    || closure_set.contains(&candidate)
                    || plan.visible_location(&candidate.to_string()).is_some()
                    || matches!(self.lookup_registered(&candidate).await, Ok(Some(_)));
                if valid {
                    references.insert(candidate);
                }
            }
            if out.fixed.is_some() && !references.is_empty() {
                let names: Vec<String> = references.iter().map(|r| self.abs(r)).collect();
                return Err(BuildFailure::new(
                    build_status::OUTPUT_REJECTED,
                    format!(
                        "fixed-output derivation '{drv_abs}' output '{}' must not reference store paths: {}",
                        out.name,
                        names.join(", ")
                    ),
                ));
            }
            let ca = out.fixed.as_ref().and_then(FixedOutput::ca_hash);
            let pi = self
                .register(&out.path, location, node, references, Some(drv_sp), ca)
                .await
                .map_err(BuildFailure::transient)?;
            infos.push(pi);
        }

        if let ExecPlan::Overlay { .. } = plan {
            let export_root = self
                .host_store_root
                .as_ref()
                .filter(|root| root.is_dir() && dir_writable(root))
                .cloned()
                .unwrap_or_else(|| self.user_store_dir.clone());
            for pi in &infos {
                self.materialize(pi, &export_root).await?;
            }
        }
        Ok(infos)
    }

    fn cleanup_direct_outputs(&self, plan: &ExecPlan, outputs: &[ResolvedOutput]) {
        if let ExecPlan::Direct { store_root } = plan {
            for out in outputs {
                let path = store_root.join(out.path.to_string());
                if fs::symlink_metadata(&path).is_ok() {
                    make_tree_writable(&path);
                    if let Err(err) = remove_path_any(&path) {
                        tracing::warn!("nix_grpc_builder: removing failed output '{}': {err}", path.display());
                    }
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl BuildDerivationHook for MantleBuildDerivationHook {
    async fn build_derivation(&self, request: BuildDerivationHookRequest) -> Result<BuildDerivationHookOutput, Status> {
        let report = self.realise(&request).await?;
        Ok(report.into_hook_output(&self.store_prefix))
    }
}

// ── helpers ──────────────────────────────────────────────────────────────────────────────────

fn failure_report(
    failure: BuildFailure,
    log_lines: Vec<Vec<u8>>,
    log_path: Option<PathBuf>,
    start: u64,
    stop: u64,
) -> MantleBuildReport {
    MantleBuildReport {
        result: WireBuildResult {
            status: failure.status,
            error_msg: failure.message,
            times_built: 0,
            is_non_deterministic: false,
            start_time: start,
            stop_time: stop,
            cpu_user_us: None,
            cpu_system_us: None,
            built_outputs: BTreeMap::new(),
        },
        outputs: Vec::new(),
        log_lines,
        log_path,
        quorum_report: None,
    }
}

// ── remote gRPC peer dispatch, FetchNars & quorum helpers ────────────────────────────────────

fn normalize_grpc_peer_url(peer_url: &str) -> Result<String, String> {
    let trimmed = peer_url.trim();
    if trimmed.is_empty() {
        return Err("empty gRPC peer URL".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("grpc://") {
        Ok(format!("http://{rest}"))
    } else if let Some(rest) = trimmed.strip_prefix("grpcs://") {
        Ok(format!("https://{rest}"))
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("http://{trimmed}"))
    }
}

fn is_success_build_status(status: u64) -> bool {
    matches!(status, build_status::BUILT | build_status::SUBSTITUTED | build_status::ALREADY_VALID)
}

fn normalize_output_basename(raw: &str, store_prefix: &str) -> String {
    let prefix = format!("{}/", store_prefix.trim_end_matches('/'));
    if let Some(stripped) = raw.strip_prefix(&prefix) {
        return stripped.to_string();
    }
    raw.rsplit('/').next().unwrap_or(raw).to_string()
}

fn parse_store_path_with_prefix(raw: &str, store_prefix: &str) -> Result<StorePath<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty store path".to_string());
    }
    let prefix = store_prefix.trim_end_matches('/');
    let parsed = if trimmed.starts_with('/') {
        StorePath::<String>::from_absolute_path_with_prefix(trimmed.as_bytes(), prefix)
    } else {
        StorePath::<String>::from_bytes(trimmed.as_bytes())
    };
    parsed.map_err(|err| format!("invalid store path '{raw}' for store '{prefix}': {err}"))
}

fn evaluate_quorum_verdicts(
    required: usize,
    declared_basenames: &[String],
    verdicts: Vec<QuorumPeerVerdict>,
) -> (QuorumVerificationReport, Vec<String>) {
    let mut hash_sets_by_output: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut groups: BTreeMap<BTreeMap<String, String>, Vec<String>> = BTreeMap::new();

    for verdict in &verdicts {
        if !is_success_build_status(u64::from(verdict.status)) {
            continue;
        }
        let mut fingerprint = BTreeMap::new();
        let mut complete = true;
        for base in declared_basenames {
            match verdict.output_nar_hashes.get(base) {
                Some(hash) if !hash.is_empty() => {
                    let normalized = hash.to_ascii_lowercase();
                    hash_sets_by_output.entry(base.clone()).or_default().insert(normalized.clone());
                    fingerprint.insert(base.clone(), normalized);
                }
                _ => {
                    complete = false;
                    break;
                }
            }
        }
        if complete {
            groups.entry(fingerprint).or_default().push(verdict.peer.clone());
        }
    }

    let mismatched_outputs: Vec<String> = hash_sets_by_output
        .into_iter()
        .filter(|(_, hashes)| hashes.len() > 1)
        .map(|(base, _)| base)
        .collect();

    let agreeing_peers = groups.into_values().max_by_key(Vec::len).unwrap_or_default();
    let agreed = agreeing_peers.len();

    (
        QuorumVerificationReport {
            required,
            agreed,
            verdicts,
            mismatched_outputs,
        },
        agreeing_peers,
    )
}

fn format_quorum_rejection(drv_abs: &str, report: &QuorumVerificationReport) -> String {
    if !report.mismatched_outputs.is_empty() {
        let mut details = Vec::with_capacity(report.mismatched_outputs.len());
        for out_base in &report.mismatched_outputs {
            let mut peer_hashes = Vec::new();
            for verdict in &report.verdicts {
                if let Some(hash) = verdict.output_nar_hashes.get(out_base) {
                    peer_hashes.push(format!("{}={hash}", verdict.peer));
                }
            }
            details.push(format!("{out_base} [{}]", peer_hashes.join(", ")));
        }
        return format!(
            "quorum output hash mismatch for '{drv_abs}': required {}, agreed {}; divergent outputs: {}",
            report.required,
            report.agreed,
            details.join("; ")
        );
    }
    let summary: Vec<String> = report
        .verdicts
        .iter()
        .map(|v| match &v.error_msg {
            Some(err) => format!("{}(status={}, err={err})", v.peer, v.status),
            None => format!("{}(status={})", v.peer, v.status),
        })
        .collect();
    format!(
        "quorum not reached for '{drv_abs}': required {}, agreed {}; verdicts: {}",
        report.required,
        report.agreed,
        summary.join("; ")
    )
}

/// Dispatch a `BuildDerivation` request to a remote `nix.remote.NixRemote` gRPC peer,
/// drain the streamed `BuildDerivationChunk` events, and decode the final verdict and outputs.
pub async fn dispatch_build_to_grpc_peer(
    peer_url: &str,
    req: &BuildDerivationHookRequest,
    timeout: Duration,
) -> Result<(WireBuildResult, Vec<WireValidPathInfo>), String> {
    let endpoint_url = normalize_grpc_peer_url(peer_url)?;
    let drv_bytes = if req.drv_wire_bytes.is_empty() {
        let mut encoded = Vec::new();
        encode_basic_derivation(&mut encoded, &req.parsed_drv)
            .map_err(|err| format!("encoding BasicDerivation for peer '{peer_url}': {err}"))?;
        encoded
    } else {
        req.drv_wire_bytes.clone()
    };

    let proto_req = BuildDerivationRequest {
        drv_path: req.drv_path.clone(),
        drv: drv_bytes,
        build_mode: req.build_mode,
        protocol: req.protocol,
        assign_id: req.assign_id,
        build_timeout: req.build_timeout,
        max_silent_time: req.max_silent_time,
    };

    let work = async {
        let mut endpoint = tonic::transport::Endpoint::from_shared(endpoint_url.clone())
            .map_err(|err| format!("invalid gRPC peer endpoint '{peer_url}': {err}"))?;
        if !timeout.is_zero() {
            endpoint = endpoint.connect_timeout(timeout).timeout(timeout);
        }
        let channel = endpoint.connect().await.map_err(|err| format!("connecting to gRPC peer '{peer_url}': {err}"))?;
        let mut client = NixRemoteClient::new(channel);
        let mut stream = client
            .build_derivation(proto_req)
            .await
            .map_err(|err| format!("BuildDerivation RPC on peer '{peer_url}' failed: {err}"))?
            .into_inner();

        let mut done = None;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|err| format!("reading BuildDerivation chunk from '{peer_url}': {err}"))?;
            if let Some(build_derivation_chunk::Event::Done(d)) = chunk.event {
                done = Some(d);
            }
        }
        let done = done.ok_or_else(|| format!("gRPC peer '{peer_url}' closed BuildDerivation stream without Done"))?;
        let result = decode_build_result(&mut Cursor::new(&done.result))
            .map_err(|err| format!("decoding BuildResult from peer '{peer_url}': {err}"))?;
        let mut outputs = Vec::with_capacity(done.outputs.len());
        for pi in done.outputs {
            let info = decode_unkeyed_valid_path_info(&mut Cursor::new(&pi.info))
                .map_err(|err| format!("decoding ValidPathInfo '{}' from peer '{peer_url}': {err}", pi.path))?;
            outputs.push(WireValidPathInfo { path: pi.path, info });
        }
        Ok((result, outputs))
    };

    if timeout.is_zero() {
        work.await
    } else {
        tokio::time::timeout(timeout, work)
            .await
            .map_err(|_| format!("gRPC peer '{peer_url}' timed out after {}s", timeout.as_secs()))?
    }
}

/// Fetch build outputs from a remote `nix.remote.NixRemote` gRPC peer via `FetchNars`,
/// verify each output's exact SHA-256 NAR hash and byte length, ingest into `store`, and
/// export to `host_store_root` (when writable) or `user_store_dir`.
pub async fn fetch_outputs_from_grpc_peer(
    peer_url: &str,
    store: &StoreHandle,
    host_store_root: Option<&Path>,
    user_store_dir: &Path,
    outputs: &[WireValidPathInfo],
) -> Result<(), String> {
    if outputs.is_empty() {
        return Ok(());
    }
    let endpoint_url = normalize_grpc_peer_url(peer_url)?;
    let channel = tonic::transport::Endpoint::from_shared(endpoint_url)
        .map_err(|err| format!("invalid gRPC peer endpoint '{peer_url}': {err}"))?
        .connect()
        .await
        .map_err(|err| format!("connecting to gRPC peer '{peer_url}' for FetchNars: {err}"))?;
    let mut client = NixRemoteClient::new(channel);

    let req_paths: Vec<String> = outputs.iter().map(|o| o.path.clone()).collect();
    let mut stream = client
        .fetch_nars(FetchNarsRequest { paths: req_paths })
        .await
        .map_err(|err| format!("FetchNars RPC on peer '{peer_url}' failed: {err}"))?
        .into_inner();

    let mut compressed = Vec::new();
    while let Some(frame) = stream.next().await {
        let frame = frame.map_err(|err| format!("reading FetchNars frame from '{peer_url}': {err}"))?;
        compressed.extend_from_slice(&frame.data);
    }

    let decompressed = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let mut decoder = crunch_build::fetcher::decompress_reader("fetch-nars.zst", Cursor::new(compressed))
            .map_err(|err| format!("initializing FetchNars zstd decoder: {err}"))?;
        let mut out = Vec::new();
        let limit = u64::try_from(MAX_FETCH_NARS_DECOMPRESSED_BYTES).unwrap_or(u64::MAX);
        io::Read::read_to_end(&mut io::Read::take(&mut decoder, limit.saturating_add(1)), &mut out)
            .map_err(|err| format!("decompressing FetchNars zstd stream: {err}"))?;
        if out.len() > MAX_FETCH_NARS_DECOMPRESSED_BYTES {
            return Err(format!(
                "FetchNars decompressed stream exceeds limit of {MAX_FETCH_NARS_DECOMPRESSED_BYTES} bytes"
            ));
        }
        Ok(out)
    })
    .await
    .map_err(|err| format!("FetchNars decompression task panicked: {err}"))??;

    let expected_total: usize = outputs.iter().try_fold(0usize, |acc, o| {
        let sz = usize::try_from(o.info.nar_size)
            .map_err(|_| format!("NAR size {} overflows usize for '{}'", o.info.nar_size, o.path))?;
        acc.checked_add(sz).ok_or_else(|| format!("total FetchNars size overflow at '{}'", o.path))
    })?;
    if decompressed.len() != expected_total {
        return Err(format!(
            "FetchNars from '{peer_url}' size mismatch: expected {expected_total} bytes across {} output(s), got {}",
            outputs.len(),
            decompressed.len()
        ));
    }

    let store_prefix = store.store_dir().trim_end_matches('/');
    let export_root = host_store_root
        .filter(|root| root.is_dir() && dir_writable(root))
        .map_or_else(|| user_store_dir.to_path_buf(), Path::to_path_buf);

    let mut offset = 0usize;
    for output in outputs {
        let nar_size = usize::try_from(output.info.nar_size)
            .map_err(|_| format!("NAR size {} overflows usize for '{}'", output.info.nar_size, output.path))?;
        let nar_bytes = &decompressed[offset..offset + nar_size];
        offset += nar_size;

        let actual_sha256: [u8; 32] = Sha256::digest(nar_bytes).into();
        let actual_hex = data_encoding::HEXLOWER.encode(&actual_sha256);
        let expected_hex = output.info.nar_hash_hex.to_ascii_lowercase();
        if actual_hex != expected_hex {
            return Err(format!(
                "FetchNars hash mismatch for '{}' from '{peer_url}': expected sha256:{expected_hex}, got sha256:{actual_hex}",
                output.path
            ));
        }

        let sp = parse_store_path_with_prefix(&output.path, store_prefix)?;
        let mut references = Vec::with_capacity(output.info.references.len());
        for raw_ref in &output.info.references {
            references.push(parse_store_path_with_prefix(raw_ref, store_prefix)?);
        }
        let deriver = if output.info.deriver.is_empty() {
            None
        } else {
            Some(parse_store_path_with_prefix(&output.info.deriver, store_prefix)?)
        };
        let ca = if output.info.ca.is_empty() {
            None
        } else {
            Some(
                CAHash::from_nix_hex_str(&output.info.ca)
                    .ok_or_else(|| format!("invalid CA hash '{}' for '{}'", output.info.ca, output.path))?,
            )
        };
        let mut signatures = Vec::new();
        for sig in &output.info.sigs {
            if let Ok(parsed) = Signature::<String>::parse(sig) {
                signatures.push(parsed);
            }
        }

        let mut cursor = Cursor::new(nar_bytes);
        let (node, ingested_sha256, ingested_size) =
            ingest_nar_and_hash(store.blob_service(), store.directory_service(), &mut cursor, &ca)
                .await
                .map_err(|err| format!("ingesting NAR for '{}' from '{peer_url}': {err}", output.path))?;

        if ingested_size != output.info.nar_size || ingested_sha256 != actual_sha256 {
            return Err(format!(
                "ingested NAR parity mismatch for '{}' from '{peer_url}': expected {} bytes sha256:{actual_hex}, got {ingested_size} bytes sha256:{}",
                output.path,
                output.info.nar_size,
                data_encoding::HEXLOWER.encode(&ingested_sha256)
            ));
        }

        let path_info = PathInfo {
            store_path: sp.clone(),
            node: node.clone(),
            references,
            nar_size: ingested_size,
            nar_sha256: ingested_sha256,
            signatures,
            deriver,
            ca,
        };
        store
            .pathinfo_service()
            .put(path_info)
            .await
            .map_err(|err| format!("persisting PathInfo for '{sp}': {err}"))?;

        fs::create_dir_all(&export_root)
            .map_err(|err| format!("creating export store dir '{}': {err}", export_root.display()))?;
        let dest = export_root.join(sp.to_string());
        if fs::symlink_metadata(&dest).is_err() {
            let dest_str = dest.to_string_lossy().into_owned();
            let bs = store.blob_service();
            let ds = store.directory_service();
            if let Err(err) = export_castore_to_disk(&node, &dest_str, &bs, &ds).await {
                let _ = remove_path_any(&dest);
                return Err(format!("exporting fetched output '{sp}' to '{}': {err}", export_root.display()));
            }
        }
    }

    Ok(())
}

fn parse_fixed_output(hash_algo: &str, hash: &str) -> Result<Option<FixedOutput>, String> {
    if hash_algo.is_empty() {
        if hash.is_empty() {
            return Ok(None);
        }
        return Err(format!("output hash '{hash}' given without a hash algorithm"));
    }
    let (mode, algo_text) = if let Some(rest) = hash_algo.strip_prefix("r:") {
        (FixedHashMode::Nar, rest)
    } else if let Some(rest) = hash_algo.strip_prefix("text:") {
        (FixedHashMode::Text, rest)
    } else {
        (FixedHashMode::Flat, hash_algo)
    };
    let algo: HashAlgo =
        algo_text.parse().map_err(|err| format!("invalid output hash algorithm '{hash_algo}': {err}"))?;
    if hash.is_empty() {
        return Err(format!(
            "output hash algorithm '{hash_algo}' without a hash (floating content-addressed outputs are not supported)"
        ));
    }
    let parsed = NixHash::from_str(hash, Some(algo)).map_err(|err| format!("invalid output hash '{hash}': {err}"))?;
    if mode == FixedHashMode::Text && algo != HashAlgo::Sha256 {
        return Err(format!("text-hashed outputs require sha256, got '{hash_algo}'"));
    }
    Ok(Some(FixedOutput { mode, hash: parsed }))
}

async fn verify_fixed_output(path: &Path, fixed: &FixedOutput) -> Result<(), String> {
    let algo = fixed.hash.algo();
    let observed = match fixed.mode {
        FixedHashMode::Nar => {
            crunch_nar::observe_path_blocking(
                path.to_path_buf(),
                FilesystemNarRequest::new(algo, CaseHackPolicy::native(), MAX_OUTPUT_NAR_BYTES),
            )
            .await
            .map_err(|err| format!("hashing '{}': {err}", path.display()))?
            .digest
        }
        FixedHashMode::Flat | FixedHashMode::Text => {
            let owned = path.to_path_buf();
            tokio::task::spawn_blocking(move || -> Result<NixHash, String> {
                let meta =
                    fs::symlink_metadata(&owned).map_err(|err| format!("stating '{}': {err}", owned.display()))?;
                if !meta.is_file() {
                    return Err(format!("flat-hashed output '{}' must be a regular file", owned.display()));
                }
                if meta.len() > MAX_FLAT_OUTPUT_BYTES {
                    return Err(format!(
                        "flat-hashed output '{}' exceeds {MAX_FLAT_OUTPUT_BYTES} bytes",
                        owned.display()
                    ));
                }
                let bytes = fs::read(&owned).map_err(|err| format!("reading '{}': {err}", owned.display()))?;
                Ok(crunch_nar::digest_bytes(&bytes, algo))
            })
            .await
            .map_err(|err| format!("flat hash worker failed: {err}"))??
        }
    };
    if observed != fixed.hash {
        return Err(format!(
            "hash mismatch: specified {}, got {}",
            fixed.hash.to_sri_string(),
            observed.to_sri_string()
        ));
    }
    Ok(())
}

async fn scan_prefixed_references_blocking(
    root: PathBuf,
    store_prefix: String,
) -> Result<BTreeSet<StorePath<String>>, String> {
    tokio::task::spawn_blocking(move || scan_prefixed_references(&root, &store_prefix))
        .await
        .map_err(|err| format!("reference scan worker failed: {err}"))?
}

/// Find `<store_prefix>/<32-char nixbase32 hash>-<name>` occurrences in file contents and
/// symlink targets under `root`.
fn scan_prefixed_references(root: &Path, store_prefix: &str) -> Result<BTreeSet<StorePath<String>>, String> {
    let needle = format!("{}/", store_prefix.trim_end_matches('/')).into_bytes();
    let overlap = needle.len() + NIX_HASH_PART_CHARS + 1 + STORE_PATH_NAME_MAX_BYTES;
    let mut found = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(path) = stack.pop() {
        visited += 1;
        if visited > MAX_REFERENCE_SCAN_ENTRIES {
            return Err(format!("reference scan of '{}' exceeds {MAX_REFERENCE_SCAN_ENTRIES} entries", root.display()));
        }
        let meta = fs::symlink_metadata(&path).map_err(|err| format!("stating '{}': {err}", path.display()))?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            let target = fs::read_link(&path).map_err(|err| format!("reading link '{}': {err}", path.display()))?;
            collect_store_refs(std::os::unix::ffi::OsStrExt::as_bytes(target.as_os_str()), &needle, &mut found);
        } else if file_type.is_dir() {
            let entries = fs::read_dir(&path).map_err(|err| format!("listing '{}': {err}", path.display()))?;
            for entry in entries {
                let entry = entry.map_err(|err| format!("listing '{}': {err}", path.display()))?;
                stack.push(entry.path());
            }
        } else if file_type.is_file() {
            let mut file = fs::File::open(&path).map_err(|err| format!("opening '{}': {err}", path.display()))?;
            let mut window: Vec<u8> = Vec::with_capacity(REFERENCE_SCAN_CHUNK_BYTES + overlap);
            let mut chunk = vec![0u8; REFERENCE_SCAN_CHUNK_BYTES];
            loop {
                let read = io::Read::read(&mut file, &mut chunk)
                    .map_err(|err| format!("reading '{}': {err}", path.display()))?;
                if read == 0 {
                    break;
                }
                window.extend_from_slice(&chunk[..read]);
                collect_store_refs(&window, &needle, &mut found);
                if window.len() > overlap {
                    let keep_from = window.len() - overlap;
                    window.drain(..keep_from);
                }
            }
        }
    }
    Ok(found)
}

fn collect_store_refs(haystack: &[u8], needle: &[u8], out: &mut BTreeSet<StorePath<String>>) {
    if needle.is_empty() || haystack.len() < needle.len() + NIX_HASH_PART_CHARS + 2 {
        return;
    }
    let mut idx = 0usize;
    while idx + needle.len() <= haystack.len() {
        if &haystack[idx..idx + needle.len()] != needle {
            idx += 1;
            continue;
        }
        let start = idx + needle.len();
        let hash_end = start + NIX_HASH_PART_CHARS;
        if hash_end < haystack.len()
            && haystack[start..hash_end].iter().all(|b| is_nixbase32_char(*b))
            && haystack[hash_end] == b'-'
        {
            let mut end = hash_end + 1;
            while end < haystack.len()
                && end - hash_end <= STORE_PATH_NAME_MAX_BYTES
                && is_store_name_char(haystack[end])
            {
                end += 1;
            }
            // Store names may legally contain '.', so try progressively shorter names until one
            // parses (handles trailing punctuation such as `.../foo-1.0.`).
            let mut candidate_end = end;
            while candidate_end > hash_end + 1 {
                if let Ok(sp) = StorePath::<String>::from_bytes(&haystack[start..candidate_end]) {
                    out.insert(sp);
                    break;
                }
                candidate_end -= 1;
            }
        }
        idx = start;
    }
}

fn is_nixbase32_char(b: u8) -> bool {
    b"0123456789abcdfghijklmnpqrsvwxyz".contains(&b)
}

fn is_store_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+-._?=".contains(&b)
}

async fn pump_lines<R: AsyncRead + Unpin>(mut reader: R, tx: mpsc::Sender<Vec<u8>>) {
    let mut chunk = vec![0u8; LOG_READ_CHUNK_BYTES];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let read = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        pending.extend_from_slice(&chunk[..read]);
        while let Some(pos) = pending.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = pending.drain(..=pos).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if tx.send(line).await.is_err() {
                return;
            }
        }
        while pending.len() >= MAX_LOG_LINE_BYTES {
            let line: Vec<u8> = pending.drain(..MAX_LOG_LINE_BYTES).collect();
            if tx.send(line).await.is_err() {
                return;
            }
        }
    }
    if !pending.is_empty() {
        let _ = tx.send(pending).await;
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

fn kill_process_group(pgid: Option<u32>) {
    let Some(pgid) = pgid.and_then(|id| i32::try_from(id).ok()) else {
        return;
    };
    if pgid <= 1 {
        return;
    }
    // SAFETY: `kill` is a plain syscall; a negative pid targets the builder's own process group,
    // created with `process_group(0)` so it never includes this server process.
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

fn describe_exit(drv_abs: &str, status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        format!("builder for '{drv_abs}' failed with exit code {code}")
    } else if let Some(signal) = status.signal() {
        format!("builder for '{drv_abs}' failed due to signal {signal}")
    } else {
        format!("builder for '{drv_abs}' failed with status {status}")
    }
}

#[cfg(target_os = "linux")]
fn install_overlay_pre_exec(
    cmd: &mut tokio::process::Command,
    target: &Path,
    lowers: &[PathBuf],
    upper: &Path,
    work: &Path,
) -> Result<(), BuildFailure> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let cstring = |bytes: &[u8], what: &str| {
        CString::new(bytes).map_err(|err| BuildFailure::misc(format!("encoding overlay {what}: {err}")))
    };
    for dir in [upper, work] {
        if dir.to_string_lossy().contains([',', ':', '\0']) {
            return Err(BuildFailure::misc(format!(
                "overlay scratch directory '{}' contains characters not allowed in overlayfs options",
                dir.display()
            )));
        }
    }
    let lower_list: Vec<String> = lowers.iter().map(|dir| dir.to_string_lossy().into_owned()).collect();
    let options = format!(
        "lowerdir={},upperdir={},workdir={}",
        lower_list.join(":"),
        upper.to_string_lossy(),
        work.to_string_lossy()
    );

    // Pre-compute every buffer before fork() so the pre_exec closure performs no allocation.
    // SAFETY: `geteuid`/`getegid` are thread-safe read-only syscalls.
    let uid = unsafe { libc::geteuid() };
    // SAFETY: see above.
    let gid = unsafe { libc::getegid() };
    let setgroups_path = cstring(b"/proc/self/setgroups", "setgroups path")?;
    let uid_map_path = cstring(b"/proc/self/uid_map", "uid_map path")?;
    let gid_map_path = cstring(b"/proc/self/gid_map", "gid_map path")?;
    let setgroups_bytes = b"deny\n".to_vec();
    let uid_map_bytes = format!("{uid} {uid} 1\n").into_bytes();
    let gid_map_bytes = format!("{gid} {gid} 1\n").into_bytes();
    let fs_type = cstring(b"overlay", "fs type")?;
    let target_c = cstring(target.as_os_str().as_bytes(), "target")?;
    let options_c = cstring(options.as_bytes(), "options")?;

    // SAFETY: the closure runs in the forked child before `execve` and only issues
    // async-signal-safe syscalls (`unshare`, `open`, `write`, `close`, `mount`) on buffers that
    // were allocated in the parent and moved into the closure.
    unsafe {
        cmd.pre_exec(move || {
            if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) != 0 {
                return Err(io::Error::last_os_error());
            }
            write_proc_file_raw(&setgroups_path, &setgroups_bytes, true)?;
            write_proc_file_raw(&uid_map_path, &uid_map_bytes, false)?;
            write_proc_file_raw(&gid_map_path, &gid_map_bytes, false)?;
            if libc::mount(fs_type.as_ptr(), target_c.as_ptr(), fs_type.as_ptr(), 0, options_c.as_ptr().cast()) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn install_overlay_pre_exec(
    _cmd: &mut tokio::process::Command,
    _target: &Path,
    _lowers: &[PathBuf],
    _upper: &Path,
    _work: &Path,
) -> Result<(), BuildFailure> {
    Err(BuildFailure::misc("unprivileged overlayfs builds are only supported on Linux"))
}

#[cfg(target_os = "linux")]
fn write_proc_file_raw(path: &std::ffi::CStr, data: &[u8], ignore_enoent: bool) -> io::Result<()> {
    // SAFETY: async-signal-safe `open` on a valid NUL-terminated path.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if ignore_enoent && err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(err);
    }
    let mut written = 0usize;
    let mut failure = None;
    while written < data.len() {
        // SAFETY: `fd` is open and `data[written..]` is valid readable memory.
        let rc = unsafe { libc::write(fd, data[written..].as_ptr().cast(), data.len() - written) };
        if rc < 0 {
            failure = Some(io::Error::last_os_error());
            break;
        }
        written += rc.cast_unsigned();
    }
    // SAFETY: closing the descriptor opened above.
    unsafe {
        libc::close(fd);
    }
    failure.map_or(Ok(()), Err)
}

fn remove_path_any(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Best-effort `u+rwx` on every directory under `root` so read-only build trees (and overlayfs
/// `work/work` dirs) can be removed.
fn make_tree_writable(root: &Path) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode | 0o700));
        }
        if let Ok(entries) = fs::read_dir(&path) {
            stack.extend(entries.flatten().map(|entry| entry.path()));
        }
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn dir_writable(dir: &Path) -> bool {
    static PROBE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let probe = dir.join(format!(
        ".mantle-write-probe-{}-{}",
        std::process::id(),
        PROBE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    match fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn current_nix_system() -> String {
    let arch = match std::env::consts::ARCH {
        "x86" => "i686",
        other => other,
    };
    format!("{arch}-{}", std::env::consts::OS)
}

// ── systemd socket activation ────────────────────────────────────────────────────────────────

/// Escape one `ExecStart=` argument for systemd (specifiers, variables, quoting).
fn systemd_exec_arg(raw: &str) -> String {
    let escaped = raw.replace('%', "%%").replace('$', "$$");
    let needs_quotes =
        escaped.is_empty() || escaped.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ';'));
    if needs_quotes {
        format!("\"{}\"", escaped.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        escaped
    }
}

/// Render `mantle-grpc-store.socket` and `mantle-grpc-store.service` user units.
///
/// The socket unit listens on `bind_addr` (`host:port`, `[v6]:port`, or an absolute unix socket
/// path); the service runs `mantle store serve-grpc` and adopts the passed listener via
/// [`take_systemd_activation_listener`] / [`start_nix_grpc_server_on_listener`]. Install into
/// `~/.config/systemd/user/` and `systemctl --user enable --now mantle-grpc-store.socket`.
#[must_use]
pub fn render_grpc_systemd_user_units(mantle_bin: &Path, bind_addr: &str, host_store: &Path) -> (String, String) {
    let bind_escaped = bind_addr.trim().replace('%', "%%");
    let socket = format!(
        "# Generated by mantle (nix_grpc_builder); socket-activated Nix remote gRPC store.\n\
         [Unit]\n\
         Description=Mantle NixRemote gRPC store socket ({bind_escaped})\n\
         PartOf={GRPC_STORE_SERVICE_UNIT}\n\
         \n\
         [Socket]\n\
         ListenStream={bind_escaped}\n\
         Accept=no\n\
         NoDelay=true\n\
         Backlog=1024\n\
         Service={GRPC_STORE_SERVICE_UNIT}\n\
         \n\
         [Install]\n\
         WantedBy=sockets.target\n"
    );
    let exec_args = [
        mantle_bin.to_string_lossy().into_owned(),
        "store".to_string(),
        "serve-grpc".to_string(),
        "--bind".to_string(),
        bind_addr.trim().to_string(),
        "--host-store".to_string(),
        host_store.to_string_lossy().into_owned(),
        "--trusted".to_string(),
    ];
    let exec_start = exec_args.iter().map(|arg| systemd_exec_arg(arg)).collect::<Vec<_>>().join(" ");
    let service = format!(
        "# Generated by mantle (nix_grpc_builder); socket-activated Nix remote gRPC store.\n\
         [Unit]\n\
         Description=Mantle NixRemote gRPC store (mantle store serve-grpc)\n\
         Requires={GRPC_STORE_SOCKET_UNIT}\n\
         After={GRPC_STORE_SOCKET_UNIT} network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n\
         Environment=RUST_LOG=info\n\
         Restart=on-failure\n\
         RestartSec=2s\n\
         KillMode=mixed\n\
         TimeoutStopSec=30s\n\
         LimitNOFILE=65536\n\
         \n\
         [Install]\n\
         Also={GRPC_STORE_SOCKET_UNIT}\n"
    );
    (socket, service)
}

/// Number of sockets systemd passed to this process (`sd_listen_fds` semantics): zero unless
/// `LISTEN_PID` names `current_pid` and `LISTEN_FDS` is a non-negative integer.
#[must_use]
pub fn systemd_listen_fd_count(listen_pid: Option<&str>, listen_fds: Option<&str>, current_pid: u32) -> usize {
    let Some(pid) = listen_pid.and_then(|raw| raw.trim().parse::<u32>().ok()) else {
        return 0;
    };
    if pid != current_pid {
        return 0;
    }
    listen_fds.and_then(|raw| raw.trim().parse::<usize>().ok()).unwrap_or(0)
}

static ACTIVATION_LISTENER_TAKEN: AtomicBool = AtomicBool::new(false);

/// Adopt the single TCP listener passed by systemd socket activation (fd 3), if any.
///
/// Returns `Ok(None)` when the process was not socket-activated. Ownership of fd 3 is taken at
/// most once per process; later calls return `Ok(None)`.
pub fn take_systemd_activation_listener() -> io::Result<Option<std::net::TcpListener>> {
    let count = systemd_listen_fd_count(
        std::env::var("LISTEN_PID").ok().as_deref(),
        std::env::var("LISTEN_FDS").ok().as_deref(),
        std::process::id(),
    );
    if count == 0 {
        return Ok(None);
    }
    if count != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected exactly one socket-activated listener, systemd passed {count}"),
        ));
    }
    if ACTIVATION_LISTENER_TAKEN.swap(true, Ordering::SeqCst) {
        return Ok(None);
    }
    // SAFETY: `fcntl(F_SETFD)` on the systemd-provided descriptor; failure is reported.
    if unsafe { libc::fcntl(SD_LISTEN_FDS_START, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: systemd hands this process exclusive ownership of fd 3 (`LISTEN_PID` matched and
    // `ACTIVATION_LISTENER_TAKEN` guarantees it is wrapped only once).
    let listener = unsafe { <std::net::TcpListener as std::os::fd::FromRawFd>::from_raw_fd(SD_LISTEN_FDS_START) };
    listener.local_addr()?;
    listener.set_nonblocking(true)?;
    Ok(Some(listener))
}

/// Handle to a `nix.remote.NixRemote` server running on an adopted listener.
pub struct ListenerNixGrpcServer {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Result<(), crunch_store::Error>>>,
}

impl ListenerNixGrpcServer {
    /// Bound socket address.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// `grpc://<addr>` URL for `iets --builder`.
    #[must_use]
    pub fn grpc_url(&self) -> String {
        format!("grpc://{}", self.addr)
    }

    /// `http://<addr>` URL for `tonic::transport::Endpoint`.
    #[must_use]
    pub fn http_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Trigger graceful shutdown and wait for the server task.
    pub async fn shutdown(mut self) -> Result<(), crunch_store::Error> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.await
                .map_err(|err| crunch_store::Error::Store(format!("nix gRPC server task panicked: {err}")))??;
        }
        Ok(())
    }
}

impl Drop for ListenerNixGrpcServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Serve `nix.remote.NixRemote` on an already-bound (e.g. socket-activated) TCP listener.
pub async fn start_nix_grpc_server_on_listener(
    store: Arc<StoreHandle>,
    config: NixGrpcServerConfig,
    listener: std::net::TcpListener,
    build_hook: Option<Arc<dyn BuildDerivationHook>>,
) -> Result<ListenerNixGrpcServer, crunch_store::Error> {
    if config.store_dir.is_empty() || !config.store_dir.starts_with('/') {
        return Err(crunch_store::Error::Store(format!(
            "nix gRPC server store_dir must be an absolute path, got {:?}",
            config.store_dir
        )));
    }
    listener
        .set_nonblocking(true)
        .map_err(|err| crunch_store::Error::Store(format!("configuring adopted listener: {err}")))?;
    let listener = tokio::net::TcpListener::from_std(listener)
        .map_err(|err| crunch_store::Error::Store(format!("registering adopted listener: {err}")))?;
    let addr = listener
        .local_addr()
        .map_err(|err| crunch_store::Error::Store(format!("reading adopted listener address: {err}")))?;

    let mut service = NixRemoteService::new(store, config).with_advertise_addr(addr.to_string());
    if let Some(hook) = build_hook {
        service = service.with_build_hook(hook);
    }
    let incoming = futures::stream::unfold(listener, |listener| async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    return Some((Ok::<_, io::Error>(stream), listener));
                }
                Err(err) => {
                    tracing::warn!("nix_grpc_builder: accept failed on adopted listener: {err}");
                    tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                }
            }
        }
    });
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(service.clone().into_server())
            .add_service(service.into_scheduler_server())
            .serve_with_incoming_shutdown(incoming, async move {
                let _ = shutdown_rx.await;
            })
            .await
            .map_err(|err| crunch_store::Error::Store(format!("nix gRPC server error: {err}")))
    });
    Ok(ListenerNixGrpcServer {
        addr,
        shutdown_tx: Some(shutdown_tx),
        task: Some(task),
    })
}

#[cfg(test)]
mod tests {
    use crunch_store::StoreBackend;
    use crunch_store::StoreConfig;
    use crunch_store::StoreFallbackMode;
    use crunch_store::nix_grpc_server::WireBasicDerivationOutput;
    use crunch_store::nix_grpc_server::proto::GetBuildLogRequest;
    use crunch_store::nix_grpc_server::proto::QueryPathInfosRequest;
    use crunch_store::nix_grpc_server::proto::QueryValidPathsRequest;
    use crunch_store::nix_grpc_server::proto::StoreInfoRequest;
    use crunch_store::nix_grpc_server::start_nix_grpc_server_with_hook;

    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        store_dir: String,
        store: Arc<StoreHandle>,
        user_store: PathBuf,
        logs: PathBuf,
    }

    impl Fixture {
        fn abs(&self, sp: &StorePath<String>) -> String {
            format!("{}/{sp}", self.store_dir)
        }

        fn physical(&self, sp: &StorePath<String>) -> PathBuf {
            PathBuf::from(&self.store_dir).join(sp.to_string())
        }

        fn hook(&self) -> MantleBuildDerivationHook {
            MantleBuildDerivationHook::new(Arc::clone(&self.store), self.user_store.clone())
                .with_host_store_root(Some(PathBuf::from(&self.store_dir)))
                .with_build_logs_dir(Some(self.logs.clone()))
                .with_scratch_dir(Some(self.root.join("scratch")))
        }

        fn drv(
            &self,
            outputs: &[(&str, &StorePath<String>)],
            script: &str,
            extra_env: &[(&str, String)],
            input_srcs: Vec<String>,
        ) -> WireBasicDerivation {
            let mut env = BTreeMap::new();
            env.insert("PATH".to_string(), std::env::var("PATH").unwrap_or_default());
            for (name, sp) in outputs {
                env.insert((*name).to_string(), self.abs(sp));
            }
            for (key, value) in extra_env {
                env.insert((*key).to_string(), value.clone());
            }
            WireBasicDerivation {
                outputs: outputs
                    .iter()
                    .map(|(name, sp)| WireBasicDerivationOutput {
                        name: (*name).to_string(),
                        path: self.abs(sp),
                        hash_algo: String::new(),
                        hash: String::new(),
                    })
                    .collect(),
                input_srcs,
                platform: current_nix_system(),
                builder: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script.to_string()],
                env,
            }
        }

        fn request(
            &self,
            drv_sp: &StorePath<String>,
            drv: &WireBasicDerivation,
            build_timeout: u64,
            max_silent_time: u64,
        ) -> BuildDerivationHookRequest {
            let mut wire = Vec::new();
            encode_basic_derivation(&mut wire, drv).unwrap();
            BuildDerivationHookRequest {
                drv_path: self.abs(drv_sp),
                drv_wire_bytes: wire,
                parsed_drv: drv.clone(),
                build_mode: build_mode::NORMAL,
                protocol: 0x125,
                assign_id: 1,
                build_timeout,
                max_silent_time,
            }
        }

        async fn registered(&self, sp: &StorePath<String>) -> Option<PathInfo> {
            self.store.pathinfo_service().get(*sp.digest()).await.unwrap().filter(|pi| pi.store_path == *sp)
        }
    }

    async fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let store_path = root.join("store");
        let user_store = root.join("user-store");
        let logs = root.join("logs");
        for dir in [
            &store_path,
            &user_store,
            &logs,
            &root.join("state"),
            &root.join("output"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let store_dir = store_path.to_string_lossy().into_owned();
        let store = StoreHandle::open(StoreConfig {
            backend: StoreBackend::Snix,
            state_dir: root.join("state"),
            output_dir: root.join("output"),
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: store_dir.clone(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        })
        .await
        .unwrap();
        Fixture {
            _tmp: tmp,
            root,
            store_dir,
            store: Arc::new(store),
            user_store,
            logs,
        }
    }

    fn sp(name: &str, seed: u8) -> StorePath<String> {
        StorePath::from_name_and_digest_fixed(name, [seed; 20]).unwrap()
    }

    async fn connect(url: String) -> NixRemoteClient<tonic::transport::Channel> {
        let channel = tonic::transport::Endpoint::from_shared(url).unwrap().connect().await.unwrap();
        NixRemoteClient::new(channel)
    }

    fn has_line(lines: &[Vec<u8>], needle: &str) -> bool {
        lines.iter().any(|line| line.as_slice() == needle.as_bytes())
    }

    struct StreamedBuild {
        log_lines: Vec<Vec<u8>>,
        result: WireBuildResult,
        outputs: Vec<(String, WireUnkeyedValidPathInfo)>,
    }

    async fn grpc_build(
        client: &mut NixRemoteClient<tonic::transport::Channel>,
        fx: &Fixture,
        drv_sp: &StorePath<String>,
        drv: &WireBasicDerivation,
    ) -> StreamedBuild {
        let mut wire = Vec::new();
        encode_basic_derivation(&mut wire, drv).unwrap();
        let mut stream = client
            .build_derivation(BuildDerivationRequest {
                drv_path: fx.abs(drv_sp),
                drv: wire,
                build_mode: build_mode::NORMAL,
                protocol: 0x125,
                assign_id: 7,
                build_timeout: 120,
                max_silent_time: 120,
            })
            .await
            .unwrap()
            .into_inner();
        let mut log_lines = Vec::new();
        let mut done = None;
        while let Some(chunk) = stream.next().await {
            match chunk.unwrap().event {
                Some(build_derivation_chunk::Event::LogLine(line)) => log_lines.push(line),
                Some(build_derivation_chunk::Event::Done(d)) => done = Some(d),
                Some(build_derivation_chunk::Event::Phase(_)) | None => {}
            }
        }
        let done = done.expect("BuildDerivation stream must end with Done");
        let result = decode_build_result(&mut Cursor::new(&done.result)).unwrap();
        let outputs = done
            .outputs
            .iter()
            .map(|pi| (pi.path.clone(), decode_unkeyed_valid_path_info(&mut Cursor::new(&pi.info)).unwrap()))
            .collect();
        StreamedBuild {
            log_lines,
            result,
            outputs,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_end_to_end_loopback_build_query_fetch_parity() {
        let fx = fixture().await;
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let hook = Arc::new(fx.hook().with_log_observer(obs_tx));
        let config = NixGrpcServerConfig {
            host_store_root: Some(PathBuf::from(&fx.store_dir)),
            build_logs_dir: Some(fx.logs.clone()),
            ..NixGrpcServerConfig::for_store(&fx.store)
        };
        let handle =
            start_nix_grpc_server_with_hook(Arc::clone(&fx.store), config, SocketAddr::from(([127, 0, 0, 1], 0)), hook)
                .await
                .unwrap();
        let mut client = connect(handle.http_url()).await;

        let out = sp("hello", 0x11);
        let drv_sp = sp("hello.drv", 0x12);
        let drv = fx.drv(
            &[("out", &out)],
            r#"echo building-hello; mkdir -p "$out/bin" && echo built-by-mantle > "$out/bin/hello" && echo "$out" > "$out/self"; echo to-stderr >&2"#,
            &[],
            Vec::new(),
        );

        // BuildDerivation: streamed logs + Built verdict + exact output infos.
        let built = grpc_build(&mut client, &fx, &drv_sp, &drv).await;
        assert_eq!(built.result.status, build_status::BUILT, "error: {}", built.result.error_msg);
        assert_eq!(built.result.times_built, 1);
        assert_eq!(built.result.built_outputs.get("out"), Some(&fx.abs(&out)));
        assert!(has_line(&built.log_lines, "building-hello"), "log lines: {:?}", built.log_lines);
        assert!(has_line(&built.log_lines, "to-stderr"));
        let mut observed = Vec::new();
        while let Ok(event) = obs_rx.try_recv() {
            assert_eq!(event.drv_path, fx.abs(&drv_sp));
            observed.push(event.line);
        }
        assert!(has_line(&observed, "building-hello"));
        assert!(has_line(&observed, "to-stderr"));
        assert_eq!(built.outputs.len(), 1);
        let (out_base, info) = &built.outputs[0];
        assert_eq!(out_base, &out.to_string());
        assert_eq!(info.deriver, fx.abs(&drv_sp));
        assert_eq!(info.references, vec![fx.abs(&out)], "self-reference must be detected");
        assert!(info.ultimate);
        assert_eq!(fs::read(fx.physical(&out).join("bin/hello")).unwrap(), b"built-by-mantle\n");

        // QueryValidPaths hit.
        let valid = client
            .query_valid_paths(QueryValidPathsRequest {
                paths: vec![fx.abs(&out)],
                substitute: false,
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(valid.paths, vec![out.to_string()]);

        // QueryPathInfos parity with BuildDerivationDone.outputs.
        let infos = client
            .query_path_infos(QueryPathInfosRequest {
                paths: vec![fx.abs(&out)],
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(infos.infos.len(), 1);
        let queried = decode_unkeyed_valid_path_info(&mut Cursor::new(&infos.infos[0].info)).unwrap();
        assert_eq!(queried, WireUnkeyedValidPathInfo {
            ultimate: false,
            ..info.clone()
        });

        // FetchNars exact parity: digest/size match the advertised info and crunch_nar.
        let mut frames = client
            .fetch_nars(FetchNarsRequest {
                paths: vec![fx.abs(&out)],
            })
            .await
            .unwrap()
            .into_inner();
        let mut compressed = Vec::new();
        while let Some(frame) = frames.next().await {
            compressed.extend_from_slice(&frame.unwrap().data);
        }
        let nar = zstd::stream::decode_all(Cursor::new(compressed)).unwrap();
        assert_eq!(nar.len() as u64, info.nar_size);
        assert_eq!(data_encoding::HEXLOWER.encode(&Sha256::digest(&nar)), info.nar_hash_hex);
        let observed_nar = crunch_nar::observe_path(
            &fx.physical(&out),
            FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), 1 << 30),
        )
        .unwrap();
        assert_eq!(observed_nar.nar_size, info.nar_size);
        assert_eq!(data_encoding::HEXLOWER.encode(observed_nar.digest.digest_as_bytes()), info.nar_hash_hex);
        assert!(nar.windows(b"built-by-mantle".len()).any(|w| w == b"built-by-mantle"));

        // GetBuildLog serves the persisted log.
        let mut log_stream = client
            .get_build_log(GetBuildLogRequest {
                drv_path: fx.abs(&drv_sp),
            })
            .await
            .unwrap()
            .into_inner();
        let mut log_zstd = Vec::new();
        while let Some(chunk) = log_stream.next().await {
            log_zstd.extend_from_slice(&chunk.unwrap().data);
        }
        let log_text = String::from_utf8(zstd::stream::decode_all(Cursor::new(log_zstd)).unwrap()).unwrap();
        assert!(log_text.contains("building-hello\n"));

        // Rebuild over gRPC hits the AlreadyValid fast path without running the builder.
        let again = grpc_build(&mut client, &fx, &drv_sp, &drv).await;
        assert_eq!(again.result.status, build_status::ALREADY_VALID);
        assert!(again.log_lines.is_empty());
        assert_eq!(again.outputs.len(), 1);
        assert_eq!(again.outputs[0].1.nar_hash_hex, info.nar_hash_hex);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_already_valid_fast_path_skips_builder() {
        let fx = fixture().await;
        let hook = fx.hook();
        let out = sp("fastpath", 0x13);
        let first = fx.drv(&[("out", &out)], r#"printf fast > "$out""#, &[], Vec::new());
        let report = hook.realise(&fx.request(&sp("fastpath.drv", 0x14), &first, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::BUILT, "{}", report.result.error_msg);

        // Same outputs, builder that would fail: must short-circuit as AlreadyValid.
        let failing = fx.drv(&[("out", &out)], "echo should-not-run; exit 7", &[], Vec::new());
        let again = hook.realise(&fx.request(&sp("fastpath2.drv", 0x15), &failing, 0, 0)).await.unwrap();
        assert_eq!(again.result.status, build_status::ALREADY_VALID);
        assert!(again.log_lines.is_empty());
        assert_eq!(again.outputs.len(), 1);
        assert_eq!(again.outputs[0].path, fx.abs(&out));
        assert_eq!(again.outputs[0].info.nar_hash_hex, report.outputs[0].info.nar_hash_hex);
        assert!(!again.outputs[0].info.ultimate);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_adopts_unregistered_user_store_output() {
        let fx = fixture().await;
        let hook = fx.hook();
        let out = sp("adopted", 0x16);
        let physical = fx.user_store.join(out.to_string());
        fs::create_dir_all(&physical).unwrap();
        fs::write(physical.join("file"), b"adopted\n").unwrap();
        let drv = fx.drv(&[("out", &out)], "exit 9", &[], Vec::new());
        let report = hook.realise(&fx.request(&sp("adopted.drv", 0x17), &drv, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::ALREADY_VALID, "{}", report.result.error_msg);
        let registered = fx.registered(&out).await.expect("adopted output must be registered");
        assert_eq!(registered.nar_size, report.outputs[0].info.nar_size);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_reports_permanent_failure_without_registering() {
        let fx = fixture().await;
        let hook = fx.hook();
        let out = sp("broken", 0x18);
        let drv_sp = sp("broken.drv", 0x19);
        let drv = fx.drv(&[("out", &out)], r#"mkdir -p "$out"; echo about-to-fail; exit 3"#, &[], Vec::new());
        let report = hook.realise(&fx.request(&drv_sp, &drv, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::PERMANENT_FAILURE);
        assert!(report.result.error_msg.contains("exit code 3"), "{}", report.result.error_msg);
        assert!(report.result.built_outputs.is_empty());
        assert!(report.outputs.is_empty());
        assert!(has_line(&report.log_lines, "about-to-fail"));
        assert!(fs::symlink_metadata(fx.physical(&out)).is_err(), "partial output must be removed");
        assert!(fx.registered(&out).await.is_none());
        let log_path = report.log_path.expect("failed build log must be persisted");
        assert!(fs::read_to_string(log_path).unwrap().contains("about-to-fail"));

        // Builder exits 0 without producing $out.
        let lazy = fx.drv(&[("out", &out)], "echo nothing", &[], Vec::new());
        let report = hook.realise(&fx.request(&sp("lazy.drv", 0x1a), &lazy, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::PERMANENT_FAILURE);
        assert!(report.result.error_msg.contains("failed to produce output path"), "{}", report.result.error_msg);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_honours_build_timeout_and_max_silent_time() {
        let fx = fixture().await;
        let hook = fx.hook();
        let out = sp("slow", 0x1b);
        let drv = fx.drv(&[("out", &out)], "echo start; sleep 30; mkdir \"$out\"", &[], Vec::new());

        let started = std::time::Instant::now();
        let report = hook.realise(&fx.request(&sp("slow.drv", 0x1c), &drv, 1, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::TIMED_OUT, "{}", report.result.error_msg);
        assert!(report.result.error_msg.contains("timed out after 1 seconds"));
        assert!(has_line(&report.log_lines, "start"));

        let report = hook.realise(&fx.request(&sp("silent.drv", 0x1d), &drv, 0, 1)).await.unwrap();
        assert_eq!(report.result.status, build_status::TIMED_OUT, "{}", report.result.error_msg);
        assert!(report.result.error_msg.contains("of silence"));
        assert!(started.elapsed() < Duration::from_secs(20), "timeouts must kill the builder promptly");
        assert!(fx.registered(&out).await.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_enforces_log_limit() {
        let fx = fixture().await;
        let hook = fx.hook().with_max_log_bytes(64);
        let out = sp("chatty", 0x1e);
        let drv = fx.drv(
            &[("out", &out)],
            r#"i=0; while [ $i -lt 200 ]; do echo line-$i; i=$((i+1)); done; mkdir "$out""#,
            &[],
            Vec::new(),
        );
        let report = hook.realise(&fx.request(&sp("chatty.drv", 0x1f), &drv, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::LOG_LIMIT_EXCEEDED, "{}", report.result.error_msg);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_verifies_fixed_output_hashes() {
        let fx = fixture().await;
        let hook = fx.hook();

        // Flat.
        let flat = sp("fixed-flat", 0x21);
        let mut drv = fx.drv(&[("out", &flat)], r#"printf 'fixed-content\n' > "$out""#, &[], Vec::new());
        drv.outputs[0].hash_algo = "sha256".to_string();
        drv.outputs[0].hash = data_encoding::HEXLOWER.encode(&Sha256::digest(b"fixed-content\n"));
        let report = hook.realise(&fx.request(&sp("fixed-flat.drv", 0x22), &drv, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::BUILT, "{}", report.result.error_msg);
        assert!(report.outputs[0].info.ca.starts_with("fixed:sha256:"), "{}", report.outputs[0].info.ca);

        // Flat, wrong hash.
        let wrong = sp("fixed-wrong", 0x23);
        let mut drv = fx.drv(&[("out", &wrong)], r#"printf 'other\n' > "$out""#, &[], Vec::new());
        drv.outputs[0].hash_algo = "sha256".to_string();
        drv.outputs[0].hash = data_encoding::HEXLOWER.encode(&Sha256::digest(b"fixed-content\n"));
        let report = hook.realise(&fx.request(&sp("fixed-wrong.drv", 0x24), &drv, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::OUTPUT_REJECTED);
        assert!(report.result.error_msg.contains("hash mismatch"), "{}", report.result.error_msg);
        assert!(fx.registered(&wrong).await.is_none());
        assert!(fs::symlink_metadata(fx.physical(&wrong)).is_err());

        // Recursive (NAR).
        let expected_tree = fx.root.join("expected-tree");
        fs::create_dir_all(&expected_tree).unwrap();
        fs::write(expected_tree.join("a"), b"x").unwrap();
        let expected = crunch_nar::observe_path(
            &expected_tree,
            FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), 1 << 20),
        )
        .unwrap();
        let recursive = sp("fixed-rec", 0x25);
        let mut drv = fx.drv(&[("out", &recursive)], r#"mkdir "$out"; printf x > "$out/a""#, &[], Vec::new());
        drv.outputs[0].hash_algo = "r:sha256".to_string();
        drv.outputs[0].hash = data_encoding::HEXLOWER.encode(expected.digest.digest_as_bytes());
        let report = hook.realise(&fx.request(&sp("fixed-rec.drv", 0x26), &drv, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::BUILT, "{}", report.result.error_msg);
        assert!(report.outputs[0].info.ca.starts_with("fixed:r:sha256:"), "{}", report.outputs[0].info.ca);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_materialises_castore_inputs_and_scans_references() {
        let fx = fixture().await;
        let hook = fx.hook();
        let input = sp("input-data", 0x31);
        let staging = fx.root.join("staging").join(input.to_string());
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("data"), b"from-castore\n").unwrap();
        hook.adopt_physical(&input, &staging, None, None).await.unwrap();
        assert!(fs::symlink_metadata(fx.physical(&input)).is_err());

        let out = sp("consumer", 0x32);
        let drv = fx.drv(
            &[("out", &out)],
            r#"mkdir "$out"; cat "$input/data" > "$out/copy"; echo "$input" > "$out/ref""#,
            &[("input", fx.abs(&input))],
            vec![fx.abs(&input)],
        );
        let report = hook.realise(&fx.request(&sp("consumer.drv", 0x33), &drv, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::BUILT, "{}", report.result.error_msg);
        assert_eq!(fs::read(fx.physical(&input).join("data")).unwrap(), b"from-castore\n");
        assert_eq!(fs::read(fx.physical(&out).join("copy")).unwrap(), b"from-castore\n");
        assert_eq!(report.outputs[0].info.references, vec![fx.abs(&input)]);

        // Missing inputs fail cleanly.
        let ghost = sp("ghost", 0x34);
        let out2 = sp("consumer2", 0x35);
        let drv = fx.drv(&[("out", &out2)], r#"mkdir "$out""#, &[], vec![fx.abs(&ghost)]);
        let report = hook.realise(&fx.request(&sp("consumer2.drv", 0x36), &drv, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::MISC_FAILURE);
        assert!(report.result.error_msg.contains("missing derivation inputs"), "{}", report.result.error_msg);
    }

    fn userns_overlay_supported() -> bool {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c").arg("true");
        // SAFETY: test-only probe; `unshare` is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.status().is_ok_and(|status| status.success())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_user_namespace_overlay_sees_user_store_inputs() {
        if !userns_overlay_supported() {
            eprintln!("skipping: unprivileged user namespaces unavailable");
            return;
        }
        let fx = fixture().await;
        let hook = MantleBuildDerivationHook::new(Arc::clone(&fx.store), fx.user_store.clone())
            .with_sandbox_mode(BuildSandboxMode::UserNamespaceOverlay)
            .with_build_logs_dir(Some(fx.logs.clone()))
            .with_scratch_dir(Some(fx.root.join("scratch")));
        let input = sp("ovl-input", 0x41);
        fs::create_dir_all(fx.user_store.join(input.to_string())).unwrap();
        fs::write(fx.user_store.join(input.to_string()).join("data"), b"from-user-store\n").unwrap();

        let out = sp("ovl-out", 0x42);
        let drv = fx.drv(
            &[("out", &out)],
            r#"mkdir -p "$out"; cat "$in/data" > "$out/data"; echo "$out" > "$out/self"; echo "$in" > "$out/in""#,
            &[("in", fx.abs(&input))],
            vec![fx.abs(&input)],
        );
        let report = hook.realise(&fx.request(&sp("ovl.drv", 0x43), &drv, 60, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::BUILT, "{}", report.result.error_msg);
        assert_eq!(fs::read(fx.user_store.join(out.to_string()).join("data")).unwrap(), b"from-user-store\n");
        assert!(
            fs::symlink_metadata(fx.physical(&out)).is_err(),
            "overlay builds must not write into the lower store prefix"
        );
        let mut expected_refs = vec![fx.abs(&input), fx.abs(&out)];
        expected_refs.sort();
        assert_eq!(report.outputs[0].info.references, expected_refs);
        assert!(fx.registered(&out).await.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_rejects_malformed_and_unsupported_requests() {
        let fx = fixture().await;
        let hook = fx.hook();
        let out = sp("reject", 0x51);
        let drv = fx.drv(&[("out", &out)], r#"mkdir "$out""#, &[], Vec::new());

        let not_drv = hook.realise(&fx.request(&sp("not-a-drv", 0x52), &drv, 0, 0)).await.unwrap_err();
        assert_eq!(not_drv.code(), tonic::Code::InvalidArgument);

        let mut outside = drv.clone();
        outside.outputs[0].path = format!("/elsewhere/{out}");
        let err = hook.realise(&fx.request(&sp("outside.drv", 0x53), &outside, 0, 0)).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);

        let mut foreign = drv.clone();
        foreign.platform = "riscv64-none".to_string();
        let report = hook.realise(&fx.request(&sp("foreign.drv", 0x54), &foreign, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::MISC_FAILURE);
        assert!(report.result.error_msg.contains("riscv64-none"));

        let mut check = fx.request(&sp("check.drv", 0x55), &drv, 0, 0);
        check.build_mode = build_mode::CHECK;
        let report = hook.realise(&check).await.unwrap();
        assert_eq!(report.result.status, build_status::MISC_FAILURE);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_serves_on_adopted_listener() {
        let fx = fixture().await;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let config = NixGrpcServerConfig::for_store(&fx.store);
        let server = start_nix_grpc_server_on_listener(
            Arc::clone(&fx.store),
            config,
            listener,
            Some(Arc::new(fx.hook()) as Arc<dyn BuildDerivationHook>),
        )
        .await
        .unwrap();
        assert!(server.grpc_url().starts_with("grpc://127.0.0.1:"));
        let mut client = connect(server.http_url()).await;
        let info = client.store_info(StoreInfoRequest {}).await.unwrap().into_inner();
        assert_eq!(info.trusted, Some(true));

        let out = sp("listener-out", 0x61);
        let drv = fx.drv(&[("out", &out)], r#"echo via-listener; printf ok > "$out""#, &[], Vec::new());
        let built = grpc_build(&mut client, &fx, &sp("listener.drv", 0x62), &drv).await;
        assert_eq!(built.result.status, build_status::BUILT, "{}", built.result.error_msg);
        assert!(has_line(&built.log_lines, "via-listener"));
        server.shutdown().await.unwrap();
    }

    #[test]
    fn nix_grpc_builder_systemd_listen_fd_count_matches_sd_listen_fds() {
        assert_eq!(systemd_listen_fd_count(Some("42"), Some("1"), 42), 1);
        assert_eq!(systemd_listen_fd_count(Some(" 42 "), Some("2"), 42), 2);
        assert_eq!(systemd_listen_fd_count(Some("41"), Some("1"), 42), 0);
        assert_eq!(systemd_listen_fd_count(None, Some("1"), 42), 0);
        assert_eq!(systemd_listen_fd_count(Some("42"), Some("x"), 42), 0);
        assert_eq!(systemd_listen_fd_count(Some("42"), None, 42), 0);
        // Not socket-activated in the test runner.
        assert!(take_systemd_activation_listener().unwrap().is_none());
    }

    #[test]
    fn nix_grpc_builder_renders_systemd_user_units() {
        let (socket, service) = render_grpc_systemd_user_units(
            Path::new("/opt/mantle/bin/mantle"),
            "127.0.0.1:50051",
            Path::new("/nix/store"),
        );
        assert!(socket.contains("\n[Socket]\nListenStream=127.0.0.1:50051\n"), "{socket}");
        assert!(socket.contains("\nAccept=no\n"));
        assert!(socket.contains("\nService=mantle-grpc-store.service\n"));
        assert!(socket.contains("\n[Install]\nWantedBy=sockets.target\n"));
        assert!(service.contains("\nRequires=mantle-grpc-store.socket\n"), "{service}");
        assert!(service.contains("\nAfter=mantle-grpc-store.socket network.target\n"));
        assert!(service.contains(
            "\nExecStart=/opt/mantle/bin/mantle store serve-grpc --bind 127.0.0.1:50051 --host-store /nix/store --trusted\n"
        ));
        assert!(service.contains("\nAlso=mantle-grpc-store.socket\n"));
        for unit in [&socket, &service] {
            for line in unit.lines() {
                assert!(
                    line.is_empty()
                        || line.starts_with('#')
                        || (line.starts_with('[') && line.ends_with(']'))
                        || line.split_once('=').is_some_and(|(key, _)| !key.is_empty() && !key.contains(' ')),
                    "invalid unit line: {line:?}"
                );
            }
        }

        let (socket, service) = render_grpc_systemd_user_units(
            Path::new("/home/me/100% mantle/mantle"),
            "[::1]:7000",
            Path::new("/home/me/my store"),
        );
        assert!(socket.contains("\nListenStream=[::1]:7000\n"));
        assert!(service.contains(
            "\nExecStart=\"/home/me/100%% mantle/mantle\" store serve-grpc --bind [::1]:7000 --host-store \"/home/me/my store\" --trusted\n"
        ), "{service}");
    }

    #[test]
    fn nix_grpc_builder_parses_fixed_outputs_and_scans_store_refs() {
        assert!(parse_fixed_output("", "").unwrap().is_none());
        let flat = parse_fixed_output("sha256", &"00".repeat(32)).unwrap().unwrap();
        assert_eq!(flat.mode, FixedHashMode::Flat);
        let nar = parse_fixed_output("r:sha256", &"00".repeat(32)).unwrap().unwrap();
        assert_eq!(nar.mode, FixedHashMode::Nar);
        assert!(matches!(nar.ca_hash(), Some(CAHash::Nar(_))));
        assert!(parse_fixed_output("sha256", "").is_err());
        assert!(parse_fixed_output("bogus", "00").is_err());

        let target = sp("glibc-2.40", 0x71);
        let text = format!("RPATH=/my/store/{target}/lib:/my/store/{target}/lib64 junk /my/store/notahash-x");
        let mut found = BTreeSet::new();
        collect_store_refs(text.as_bytes(), b"/my/store/", &mut found);
        assert_eq!(found.into_iter().collect::<Vec<_>>(), vec![target]);
    }

    async fn publish_to_local_cache(
        store: &StoreHandle,
        cache_dir: &Path,
        store_dir: &str,
        store_path: &StorePath<String>,
        payload: &[u8],
    ) -> String {
        let (signing_key, verifying_key) = nix_compat::narinfo::parse_keypair(
            "cache.example.com-1:cCta2MEsRNuYCgWYyeRXLyfoFpKhQJKn8gLMeXWAb7vIpRKKo/3JoxJ24OYa3DxT2JVV38KjK/1ywHWuMe2JEw==",
        )
        .unwrap();
        fs::create_dir_all(cache_dir.join("nar")).unwrap();
        fs::write(cache_dir.join("nix-cache-info"), format!("StoreDir: {store_dir}\nWantMassQuery: 1\nPriority: 30\n"))
            .unwrap();
        let mut writer = store.blob_service().open_write().await;
        tokio::io::AsyncWriteExt::write_all(&mut writer, payload).await.unwrap();
        let digest = writer.close().await.unwrap();
        let node = Node::File {
            digest,
            size: payload.len() as u64,
            executable: false,
        };
        let mut nar = Vec::new();
        store.render_nar(&node, &mut nar).await.unwrap();
        let nar_sha256: [u8; 32] = Sha256::digest(&nar).into();
        let nar_b32 = nixbase32::encode(&nar_sha256);
        let path_b32 = nixbase32::encode(store_path.digest());
        fs::write(cache_dir.join("nar").join(format!("{path_b32}.nar")), &nar).unwrap();
        let sp_ref = store_path.as_ref();
        let empty_refs: [nix_compat::store_path::StorePathRef<'_>; 0] = [];
        let fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &sp_ref,
            &nar_sha256,
            nar.len() as u64,
            empty_refs.iter(),
            store_dir,
        );
        let sig = signing_key.sign(fp.as_bytes());
        let narinfo = format!(
            "StorePath: {store_dir}/{store_path}\n\
             URL: nar/{path_b32}.nar\n\
             Compression: none\n\
             FileHash: sha256:{nar_b32}\n\
             FileSize: {}\n\
             NarHash: sha256:{nar_b32}\n\
             NarSize: {}\n\
             References: \n\
             Sig: {sig}\n",
            nar.len(),
            nar.len()
        );
        fs::write(cache_dir.join(format!("{path_b32}.narinfo")), narinfo).unwrap();
        verifying_key.to_string()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_substitutes_outputs_and_missing_inputs_from_cache() {
        let fx = fixture().await;
        let publisher_root = fx.root.join("publisher");
        fs::create_dir_all(publisher_root.join("state")).unwrap();
        fs::create_dir_all(publisher_root.join("output")).unwrap();
        let publisher = StoreHandle::open(StoreConfig {
            backend: StoreBackend::Snix,
            state_dir: publisher_root.join("state"),
            output_dir: publisher_root.join("output"),
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: fx.store_dir.clone(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        })
        .await
        .unwrap();

        let cache_dir = fx.root.join("binary-cache");
        let cached_out = sp("cached-out", 0x72);
        let verifying_key =
            publish_to_local_cache(&publisher, &cache_dir, &fx.store_dir, &cached_out, b"from-substituter\n").await;
        let cached_in = sp("cached-in", 0x73);
        publish_to_local_cache(&publisher, &cache_dir, &fx.store_dir, &cached_in, b"input-from-cache\n").await;

        let hook = fx
            .hook()
            .with_substituters(vec![cache_dir.to_string_lossy().into_owned()])
            .with_trusted_public_keys(vec![verifying_key]);

        // 1. Output substitution fast-path (builder would fail if executed).
        let drv = fx.drv(&[("out", &cached_out)], "exit 99", &[], Vec::new());
        let report = hook.realise(&fx.request(&sp("cached-out.drv", 0x74), &drv, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::SUBSTITUTED, "{}", report.result.error_msg);
        assert!(report.log_lines.is_empty());
        assert_eq!(report.outputs.len(), 1);
        assert!(fx.registered(&cached_out).await.is_some());

        // 2. Missing input pulled from substituter, then built.
        let built_out = sp("built-from-cached-in", 0x75);
        let drv = fx.drv(
            &[("out", &built_out)],
            r#"mkdir "$out"; cat "$src" > "$out/copied""#,
            &[("src", fx.abs(&cached_in))],
            vec![fx.abs(&cached_in)],
        );
        let report = hook.realise(&fx.request(&sp("built-from-cached-in.drv", 0x76), &drv, 0, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::BUILT, "{}", report.result.error_msg);
        assert_eq!(fs::read(fx.physical(&built_out).join("copied")).unwrap(), b"input-from-cache\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_substitution_fails_closed_when_trusted_public_keys_empty() {
        let fx = fixture().await;
        let publisher_root = fx.root.join("publisher-empty-keys");
        fs::create_dir_all(publisher_root.join("state")).unwrap();
        fs::create_dir_all(publisher_root.join("output")).unwrap();
        let publisher = StoreHandle::open(StoreConfig {
            backend: StoreBackend::Snix,
            state_dir: publisher_root.join("state"),
            output_dir: publisher_root.join("output"),
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: fx.store_dir.clone(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        })
        .await
        .unwrap();

        let cache_dir = fx.root.join("binary-cache-empty-keys");
        let cached_out = sp("cached-out-no-keys", 0x77);
        publish_to_local_cache(&publisher, &cache_dir, &fx.store_dir, &cached_out, b"from-substituter\n").await;

        // No trusted_public_keys configured -> substitution must refuse to run (fail-closed).
        let hook = fx.hook().with_substituters(vec![cache_dir.to_string_lossy().into_owned()]);
        let drv = fx.drv(&[("out", &cached_out)], "exit 99", &[], Vec::new());
        let report = hook.realise(&fx.request(&sp("cached-out-no-keys.drv", 0x78), &drv, 0, 0)).await.unwrap();
        assert_ne!(
            report.result.status,
            build_status::SUBSTITUTED,
            "substitution must fail closed when trusted_public_keys is empty"
        );
        assert!(fx.registered(&cached_out).await.is_none());
    }

    async fn open_isolated_peer_store(
        peer_root: &Path,
        logical_store_dir: &str,
    ) -> (Arc<StoreHandle>, PathBuf, PathBuf) {
        let peer_user_store = peer_root.join("user-store");
        let peer_logs = peer_root.join("logs");
        for dir in [
            &peer_user_store,
            &peer_logs,
            &peer_root.join("state"),
            &peer_root.join("output"),
            &peer_root.join("scratch"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let store = StoreHandle::open(StoreConfig {
            backend: StoreBackend::Snix,
            state_dir: peer_root.join("state"),
            output_dir: peer_root.join("output"),
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: logical_store_dir.to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        })
        .await
        .unwrap();
        (Arc::new(store), peer_user_store, peer_logs)
    }

    struct TamperingPeerHook {
        inner: MantleBuildDerivationHook,
        replacement_script: String,
    }

    #[async_trait::async_trait]
    impl BuildDerivationHook for TamperingPeerHook {
        async fn build_derivation(
            &self,
            mut request: BuildDerivationHookRequest,
        ) -> Result<BuildDerivationHookOutput, Status> {
            let mut drv = if request.drv_wire_bytes.is_empty() {
                request.parsed_drv.clone()
            } else {
                parse_basic_derivation(&request.drv_wire_bytes)
                    .map_err(|err| Status::invalid_argument(format!("invalid drv: {err}")))?
            };
            drv.args = vec!["-c".to_string(), self.replacement_script.clone()];
            let mut wire = Vec::new();
            encode_basic_derivation(&mut wire, &drv)
                .map_err(|err| Status::internal(format!("re-encoding tampered drv: {err}")))?;
            request.drv_wire_bytes = wire;
            request.parsed_drv = drv;
            self.inner.build_derivation(request).await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_quorum_2_of_2_bit_exact_agreement() {
        let fx = fixture().await;
        let peer_root = fx.root.join("peer-agree");
        let (peer_store, peer_user_store, peer_logs) = open_isolated_peer_store(&peer_root, &fx.store_dir).await;

        let peer_sandbox = if userns_overlay_supported() {
            BuildSandboxMode::UserNamespaceOverlay
        } else {
            BuildSandboxMode::Direct
        };
        let peer_hook = Arc::new(
            MantleBuildDerivationHook::new(Arc::clone(&peer_store), peer_user_store)
                .with_sandbox_mode(peer_sandbox)
                .with_build_logs_dir(Some(peer_logs))
                .with_scratch_dir(Some(peer_root.join("scratch"))),
        );
        let peer_config = NixGrpcServerConfig::for_store(&peer_store);
        let peer_handle = start_nix_grpc_server_with_hook(
            Arc::clone(&peer_store),
            peer_config,
            SocketAddr::from(([127, 0, 0, 1], 0)),
            peer_hook,
        )
        .await
        .unwrap();

        let primary_hook = fx.hook().with_quorum_mesh(QuorumMeshConfig {
            peers: vec![peer_handle.grpc_url()],
            quorum_threshold: 2,
            offload_mode: MeshOffloadMode::Auto,
            require_bit_exact_quorum: true,
            peer_timeout_secs: 60,
        });

        let out = sp("quorum-agree", 0x81);
        let drv_sp = sp("quorum-agree.drv", 0x82);
        let drv = fx.drv(
            &[("out", &out)],
            r#"mkdir -p "$out/bin" && printf 'quorum-bit-exact-v1\n' > "$out/bin/app""#,
            &[],
            Vec::new(),
        );

        let report = primary_hook.realise(&fx.request(&drv_sp, &drv, 60, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::BUILT, "{}", report.result.error_msg);
        assert_eq!(report.outputs.len(), 1);
        assert_eq!(report.outputs[0].path, fx.abs(&out));

        let qr = report.quorum_report.as_ref().expect("quorum report must be attached");
        assert_eq!(qr.required, 2);
        assert_eq!(qr.agreed, 2);
        assert!(qr.mismatched_outputs.is_empty(), "unexpected mismatch: {:?}", qr.mismatched_outputs);
        assert_eq!(qr.verdicts.len(), 2);
        let expected_hash = &report.outputs[0].info.nar_hash_hex;
        for verdict in &qr.verdicts {
            assert_eq!(verdict.output_nar_hashes.get(&out.to_string()), Some(expected_hash));
        }

        let registered = fx.registered(&out).await.expect("quorum-verified output must be registered");
        assert_eq!(data_encoding::HEXLOWER.encode(&registered.nar_sha256), *expected_hash);
        assert_eq!(fs::read(fx.physical(&out).join("bin/app")).unwrap(), b"quorum-bit-exact-v1\n");

        peer_handle.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_quorum_2_of_2_rejects_poisoned_peer_without_admission() {
        let fx = fixture().await;
        let peer_root = fx.root.join("peer-poison");
        let (peer_store, peer_user_store, peer_logs) = open_isolated_peer_store(&peer_root, &fx.store_dir).await;

        let peer_sandbox = if userns_overlay_supported() {
            BuildSandboxMode::UserNamespaceOverlay
        } else {
            BuildSandboxMode::Direct
        };
        let peer_inner = MantleBuildDerivationHook::new(Arc::clone(&peer_store), peer_user_store)
            .with_sandbox_mode(peer_sandbox)
            .with_build_logs_dir(Some(peer_logs))
            .with_scratch_dir(Some(peer_root.join("scratch")));
        let poisoned_hook = Arc::new(TamperingPeerHook {
            inner: peer_inner,
            replacement_script: r#"mkdir -p "$out/bin" && printf 'POISONED-PEER-BYTES\n' > "$out/bin/app""#.to_string(),
        });
        let peer_config = NixGrpcServerConfig::for_store(&peer_store);
        let peer_handle = start_nix_grpc_server_with_hook(
            Arc::clone(&peer_store),
            peer_config,
            SocketAddr::from(([127, 0, 0, 1], 0)),
            poisoned_hook,
        )
        .await
        .unwrap();

        let primary_hook = fx.hook().with_quorum_mesh(QuorumMeshConfig {
            peers: vec![peer_handle.grpc_url()],
            quorum_threshold: 2,
            offload_mode: MeshOffloadMode::Auto,
            require_bit_exact_quorum: true,
            peer_timeout_secs: 60,
        });

        let out = sp("quorum-poison", 0x83);
        let drv_sp = sp("quorum-poison.drv", 0x84);
        let drv = fx.drv(
            &[("out", &out)],
            r#"mkdir -p "$out/bin" && printf 'HONEST-LOCAL-BYTES\n' > "$out/bin/app""#,
            &[],
            Vec::new(),
        );

        let report = primary_hook.realise(&fx.request(&drv_sp, &drv, 60, 0)).await.unwrap();
        assert_eq!(
            report.result.status,
            build_status::OUTPUT_REJECTED,
            "poisoned peer must fail closed with OUTPUT_REJECTED, got: {:?}",
            report.result
        );
        assert!(report.outputs.is_empty(), "rejected build must return no outputs");
        assert!(
            report.result.error_msg.contains("quorum output hash mismatch"),
            "unexpected error: {}",
            report.result.error_msg
        );
        assert!(
            report.result.error_msg.contains(&peer_handle.grpc_url()),
            "error must name divergent peer: {}",
            report.result.error_msg
        );

        let qr = report.quorum_report.as_ref().expect("quorum report must be attached");
        assert_eq!(qr.required, 2);
        assert_eq!(qr.agreed, 1);
        assert_eq!(qr.mismatched_outputs, vec![out.to_string()]);
        assert_eq!(qr.verdicts.len(), 2);
        let local_hash = qr.verdicts[0].output_nar_hashes.get(&out.to_string()).unwrap();
        let peer_hash = qr.verdicts[1].output_nar_hashes.get(&out.to_string()).unwrap();
        assert_ne!(local_hash, peer_hash);
        assert!(report.result.error_msg.contains(local_hash));
        assert!(report.result.error_msg.contains(peer_hash));

        // Fail-closed admission guarantee: local StoreHandle and disk store MUST NOT contain output.
        assert!(fx.registered(&out).await.is_none(), "divergent output must NOT be admitted into local StoreHandle");
        assert!(
            fs::symlink_metadata(fx.physical(&out)).is_err(),
            "divergent output must be cleaned from local physical store"
        );
        assert!(
            fs::symlink_metadata(fx.user_store.join(out.to_string())).is_err(),
            "divergent output must NOT exist in local user store"
        );

        peer_handle.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_remote_offload_always_fetches_verified_nars() {
        let fx = fixture().await;
        let peer_root = fx.root.join("peer-offload");
        let (peer_store, peer_user_store, peer_logs) = open_isolated_peer_store(&peer_root, &fx.store_dir).await;

        let peer_sandbox = if userns_overlay_supported() {
            BuildSandboxMode::UserNamespaceOverlay
        } else {
            BuildSandboxMode::Direct
        };
        let peer_hook = Arc::new(
            MantleBuildDerivationHook::new(Arc::clone(&peer_store), peer_user_store)
                .with_sandbox_mode(peer_sandbox)
                .with_build_logs_dir(Some(peer_logs))
                .with_scratch_dir(Some(peer_root.join("scratch"))),
        );
        let peer_config = NixGrpcServerConfig::for_store(&peer_store);
        let peer_handle = start_nix_grpc_server_with_hook(
            Arc::clone(&peer_store),
            peer_config,
            SocketAddr::from(([127, 0, 0, 1], 0)),
            peer_hook,
        )
        .await
        .unwrap();

        // Primary has host_store_root = None so fetched NARs export cleanly into fx.user_store,
        // and MeshOffloadMode::Always with quorum_threshold = 1 guarantees strictly remote execution.
        let primary_hook = MantleBuildDerivationHook::new(Arc::clone(&fx.store), fx.user_store.clone())
            .with_build_logs_dir(Some(fx.logs.clone()))
            .with_scratch_dir(Some(fx.root.join("scratch")))
            .with_quorum_mesh(QuorumMeshConfig {
                peers: vec![peer_handle.grpc_url()],
                quorum_threshold: 1,
                offload_mode: MeshOffloadMode::Always,
                require_bit_exact_quorum: true,
                peer_timeout_secs: 60,
            });

        let out = sp("remote-offloaded", 0x85);
        let drv_sp = sp("remote-offloaded.drv", 0x86);
        let drv = fx.drv(
            &[("out", &out)],
            r#"mkdir -p "$out" && printf 'built-on-remote-peer\n' > "$out/payload.txt""#,
            &[],
            Vec::new(),
        );

        let report = primary_hook.realise(&fx.request(&drv_sp, &drv, 60, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::BUILT, "{}", report.result.error_msg);
        assert_eq!(report.outputs.len(), 1);
        assert!(
            !fx.logs.join(format!("{drv_sp}.log")).exists(),
            "local builder must not have executed under MeshOffloadMode::Always"
        );

        let registered = fx
            .registered(&out)
            .await
            .expect("offloaded output must be ingested into local StoreHandle via FetchNars");
        assert_eq!(data_encoding::HEXLOWER.encode(&registered.nar_sha256), report.outputs[0].info.nar_hash_hex);
        assert_eq!(
            fs::read(fx.user_store.join(out.to_string()).join("payload.txt")).unwrap(),
            b"built-on-remote-peer\n"
        );

        peer_handle.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nix_grpc_builder_remote_offload_auto_falls_back_to_local_when_peer_unreachable() {
        let fx = fixture().await;
        let primary_hook = fx.hook().with_quorum_mesh(QuorumMeshConfig {
            peers: vec!["grpc://127.0.0.1:1".to_string()],
            quorum_threshold: 1,
            offload_mode: MeshOffloadMode::Auto,
            require_bit_exact_quorum: true,
            peer_timeout_secs: 2,
        });

        let out = sp("auto-fallback", 0x87);
        let drv_sp = sp("auto-fallback.drv", 0x88);
        let drv = fx.drv(
            &[("out", &out)],
            r#"mkdir -p "$out" && printf 'local-fallback-ok\n' > "$out/msg""#,
            &[],
            Vec::new(),
        );

        let report = primary_hook.realise(&fx.request(&drv_sp, &drv, 60, 0)).await.unwrap();
        assert_eq!(report.result.status, build_status::BUILT, "{}", report.result.error_msg);
        assert!(fx.registered(&out).await.is_some());
        assert_eq!(fs::read(fx.physical(&out).join("msg")).unwrap(), b"local-fallback-ok\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn nix_grpc_builder_live_iets_e2e_grpc_and_unix_daemon() {
        use crunch_store::nix_daemon_server::NixDaemonServerConfig;
        use crunch_store::nix_daemon_server::start_nix_daemon_server_with_arc;

        let iets_bin = Path::new("/home/brittonr/.local/bin/iets");
        if !iets_bin.is_file() {
            eprintln!("skipping live iets E2E test: {} not present", iets_bin.display());
            return;
        }
        if !Path::new("/nix/store").is_dir() {
            eprintln!("skipping live iets E2E test: /nix/store not present");
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let src_file = tmp.path().join("hello.txt");
        fs::write(&src_file, b"hello-from-mantle-iets-e2e\n").unwrap();

        let sh_path = if Path::new("/bin/sh").exists() {
            "/bin/sh"
        } else {
            "/usr/bin/env"
        };
        let host_sys = current_nix_system();
        let nix_file = tmp.path().join("t.nix");
        let nix_expr = format!(
            r#"
let
  sys = "{host_sys}";
  src = ./hello.txt;
  a = derivation {{
    name = "mantle-e2e-a";
    system = sys;
    builder = "{sh_path}";
    args = [ "-c" "while IFS= read -r line; do printf '%s\n' \"a:$line\"; done < \"${{src}}\" > \"$out\"" ];
    inherit src;
  }};
  b = derivation {{
    name = "mantle-e2e-b";
    system = sys;
    builder = "{sh_path}";
    args = [ "-c" "while IFS= read -r line; do printf '%s\n' \"b:$line\"; done < \"${{a}}\" > \"$out\"" ];
    inherit a;
  }};
  c = derivation {{
    name = "mantle-e2e-c";
    system = sys;
    builder = "{sh_path}";
    args = [ "-c" "while IFS= read -r line; do printf '%s\n' \"c:$line\"; done < \"${{b}}\" > \"$out\"" ];
    inherit b;
  }};
in {{ inherit a b c; }}
"#
        );
        fs::write(&nix_file, nix_expr).unwrap();

        // ── 1. Live `iets build` over gRPC (`NixRemote` + `Scheduler/Schedule`) ─────────
        let grpc_state_dir = tmp.path().join("grpc-state");
        let grpc_output_dir = tmp.path().join("grpc-output");
        let grpc_user_store = tmp.path().join("grpc-user-store");
        let grpc_logs = tmp.path().join("grpc-logs");
        fs::create_dir_all(&grpc_state_dir).unwrap();
        fs::create_dir_all(&grpc_output_dir).unwrap();
        fs::create_dir_all(&grpc_user_store).unwrap();
        fs::create_dir_all(&grpc_logs).unwrap();

        let grpc_store = Arc::new(
            StoreHandle::open(StoreConfig::new(
                StoreBackend::Snix,
                grpc_state_dir,
                grpc_output_dir,
                "/nix/store".to_string(),
            ))
            .await
            .unwrap(),
        );
        let grpc_cfg = NixGrpcServerConfig {
            store_dir: "/nix/store".to_string(),
            trusted: true,
            substituters: Vec::new(),
            trusted_public_keys: Vec::new(),
            host_store_root: Some(PathBuf::from("/nix/store")),
            build_logs_dir: Some(grpc_logs),
        };
        let grpc_hook: Arc<dyn BuildDerivationHook> = Arc::new(
            MantleBuildDerivationHook::from_grpc_config(Arc::clone(&grpc_store), &grpc_cfg, &grpc_user_store)
                .with_sandbox_mode(BuildSandboxMode::UserNamespaceOverlay),
        );
        let grpc_handle = start_nix_grpc_server_with_hook(
            Arc::clone(&grpc_store),
            grpc_cfg,
            SocketAddr::from(([127, 0, 0, 1], 0)),
            grpc_hook,
        )
        .await
        .unwrap();

        let grpc_url = format!("{}?insecure=true", grpc_handle.grpc_url());
        let grpc_cache = tmp.path().join("iets-grpc-cache");
        let grpc_out = tokio::process::Command::new(iets_bin)
            .arg("build")
            .arg("--builder")
            .arg(&grpc_url)
            .arg("--cache-dir")
            .arg(&grpc_cache)
            .arg("-f")
            .arg(&nix_file)
            .arg("-A")
            .arg("c")
            .output()
            .await
            .unwrap();
        let grpc_stdout = String::from_utf8_lossy(&grpc_out.stdout).trim().to_string();
        let grpc_stderr = String::from_utf8_lossy(&grpc_out.stderr).trim().to_string();
        eprintln!("[iets grpc] status={} stdout={:?}\nstderr:\n{}", grpc_out.status, grpc_stdout, grpc_stderr);
        assert!(
            grpc_out.status.success(),
            "iets build over gRPC failed ({}): stdout={grpc_stdout:?} stderr={grpc_stderr}",
            grpc_out.status
        );
        assert!(
            grpc_stdout.starts_with("/nix/store/") && grpc_stdout.ends_with("-mantle-e2e-c"),
            "unexpected gRPC output path: {grpc_stdout:?}"
        );
        let grpc_base = grpc_stdout.strip_prefix("/nix/store/").unwrap();
        assert_eq!(fs::read_to_string(grpc_user_store.join(grpc_base)).unwrap(), "c:b:a:hello-from-mantle-iets-e2e\n");
        grpc_handle.shutdown().await.unwrap();

        // ── 2. Live `iets build` over Unix nix-daemon (`BuildPathsWithResults` op 46) ──
        let unix_state_dir = tmp.path().join("unix-state");
        let unix_output_dir = tmp.path().join("unix-output");
        let unix_user_store = tmp.path().join("unix-user-store");
        let unix_logs = tmp.path().join("unix-logs");
        let unix_sock = tmp.path().join("mantle-daemon.sock");
        fs::create_dir_all(&unix_state_dir).unwrap();
        fs::create_dir_all(&unix_output_dir).unwrap();
        fs::create_dir_all(&unix_user_store).unwrap();
        fs::create_dir_all(&unix_logs).unwrap();

        let unix_store = Arc::new(
            StoreHandle::open(StoreConfig::new(
                StoreBackend::Snix,
                unix_state_dir,
                unix_output_dir,
                "/nix/store".to_string(),
            ))
            .await
            .unwrap(),
        );
        let unix_cfg = NixDaemonServerConfig {
            socket_path: unix_sock.clone(),
            store_dir: "/nix/store".to_string(),
            trusted: true,
            substituters: Vec::new(),
            trusted_public_keys: Vec::new(),
            host_store_root: Some(PathBuf::from("/nix/store")),
            build_logs_dir: Some(unix_logs),
        };
        let unix_hook: Arc<dyn BuildDerivationHook> = Arc::new(
            MantleBuildDerivationHook::from_grpc_config(
                Arc::clone(&unix_store),
                &unix_cfg.grpc_config(),
                &unix_user_store,
            )
            .with_sandbox_mode(BuildSandboxMode::UserNamespaceOverlay),
        );
        let unix_handle =
            start_nix_daemon_server_with_arc(Arc::clone(&unix_store), unix_cfg, Some(unix_hook)).await.unwrap();

        let unix_url = unix_handle.unix_url();
        let unix_cache = tmp.path().join("iets-unix-cache");
        let unix_out = tokio::process::Command::new(iets_bin)
            .arg("build")
            .arg("--builder")
            .arg(&unix_url)
            .arg("--cache-dir")
            .arg(&unix_cache)
            .arg("-f")
            .arg(&nix_file)
            .arg("-A")
            .arg("c")
            .output()
            .await
            .unwrap();
        let unix_stdout = String::from_utf8_lossy(&unix_out.stdout).trim().to_string();
        let unix_stderr = String::from_utf8_lossy(&unix_out.stderr).trim().to_string();
        eprintln!("[iets unix] status={} stdout={:?}\nstderr:\n{}", unix_out.status, unix_stdout, unix_stderr);
        assert!(
            unix_out.status.success(),
            "iets build over unix:// failed ({}): stdout={unix_stdout:?} stderr={unix_stderr}",
            unix_out.status
        );
        assert_eq!(unix_stdout, grpc_stdout, "unix:// and grpc:// must produce the exact same store path");
        assert_eq!(fs::read_to_string(unix_user_store.join(grpc_base)).unwrap(), "c:b:a:hello-from-mantle-iets-e2e\n");
        unix_handle.shutdown().await.unwrap();
    }
}
