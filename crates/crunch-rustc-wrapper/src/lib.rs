#![feature(register_tool)]
#![register_tool(tigerstyle)]
//! Bounded Unix-socket shell for the Mantle Rust compiler cache protocol.
//!
//! `crunch-rust-cache-core::wrapper` owns canonical data and decisions. This
//! crate owns policy loading, peer admission, framing, sandbox execution,
//! cache orchestration, output publication, and receipt persistence.
pub mod cc;
pub mod early_cutoff;
pub mod gocache;
pub mod iroh_mesh_cache;
pub mod observed_process;
pub mod procmacro_stream;
pub mod quorum_cli;
pub mod slots;
pub mod waits;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::ffi::CString;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crunch_rust_cache::PublishRequest;
use crunch_rust_cache::RustCache;
use crunch_rust_cache::async_put_queue::AsyncPutQueue;
use crunch_rust_cache::async_put_queue::AsyncPutQueueConfig;
use crunch_rust_cache::async_put_queue::Mutability;
use crunch_rust_cache::async_put_queue::PutBackpressurePolicy;
use crunch_rust_cache::async_put_queue::RemoteMirrorHook;
use crunch_rust_cache::async_put_queue::TieredPackConfig;
use crunch_rust_cache::async_put_queue::TieredPackStore;
use crunch_rust_cache::shared::DirectoryRustResultSource;
use crunch_rust_cache::shared::HttpRustResultSource;
use crunch_rust_cache::shared::RustResultSource;
use crunch_rust_cache::shared::SHARED_CACHE_HIT;
use crunch_rust_cache::shared::SharedPublishRequest;
use crunch_rust_cache::shared::SharedRestoreRequest;
use crunch_rust_cache::shared::SharedRustCachePolicy;
use crunch_rust_cache_core::LocalCachePolicy;
use crunch_rust_cache_core::canonical_ar::ArCanonicalizeOptions;
use crunch_rust_cache_core::canonical_archive::ARCHIVE_DETECT_PREFIX_BYTES;
use crunch_rust_cache_core::canonical_archive::ArchiveFormat;
use crunch_rust_cache_core::canonical_archive::canonicalize_if_known_archive;
use crunch_rust_cache_core::canonical_archive::detect_archive_format;
use crunch_rust_cache_core::canonical_elf::canonicalize_elf64_le_build_id;
use crunch_rust_cache_core::canonical_elf::has_elf64_le_header;
use crunch_rust_cache_core::canonical_macho::has_macho64_le_header;
use crunch_rust_cache_core::canonical_remap::ARTIFACT_ENTROPY_GATE_LIMIT_REASON_CODE;
use crunch_rust_cache_core::canonical_remap::ARTIFACT_ENTROPY_LEAK_REASON_CODE;
use crunch_rust_cache_core::canonical_remap::ArtifactEntropyCandidate;
use crunch_rust_cache_core::canonical_remap::ArtifactEntropyGateOutcome;
use crunch_rust_cache_core::canonical_remap::ArtifactEntropyGatePolicy;
use crunch_rust_cache_core::canonical_remap::CanonicalRemapInput;
use crunch_rust_cache_core::canonical_remap::evaluate_artifact_entropy_gate;
use crunch_rust_cache_core::canonical_remap::format_entropy_gate_dwarf_diagnostics;
use crunch_rust_cache_core::canonical_remap::plan_canonical_rustc_remap_args;
use crunch_rust_cache_core::shared::RustResultProducerIdentity;
use crunch_rust_cache_core::slots::SLOT_POLICY_SCHEMA;
use crunch_rust_cache_core::slots::SlotFairness;
use crunch_rust_cache_core::slots::SlotPolicy;
use crunch_rust_cache_core::wrapper::CANONICAL_SANDBOX_STAGE_ROOT;
use crunch_rust_cache_core::wrapper::CurrentManifestFacts;
use crunch_rust_cache_core::wrapper::DeclaredInput;
use crunch_rust_cache_core::wrapper::DeclaredInputKind;
use crunch_rust_cache_core::wrapper::WRAPPER_REQUEST_SCHEMA;
use crunch_rust_cache_core::wrapper::WRAPPER_RESPONSE_SCHEMA;
use crunch_rust_cache_core::wrapper::WrapperArtifactKind;
use crunch_rust_cache_core::wrapper::WrapperBypassClass;
use crunch_rust_cache_core::wrapper::WrapperDaemonPolicy;
use crunch_rust_cache_core::wrapper::WrapperDecision;
use crunch_rust_cache_core::wrapper::WrapperDisposition;
use crunch_rust_cache_core::wrapper::WrapperFailureMode;
use crunch_rust_cache_core::wrapper::WrapperInvocationManifest;
use crunch_rust_cache_core::wrapper::WrapperInvocationManifestInput;
use crunch_rust_cache_core::wrapper::WrapperOutputContract;
use crunch_rust_cache_core::wrapper::WrapperReceipt;
use crunch_rust_cache_core::wrapper::WrapperReceiptInput;
use crunch_rust_cache_core::wrapper::WrapperRequest;
use crunch_rust_cache_core::wrapper::WrapperRequestInput;
use crunch_rust_cache_core::wrapper::WrapperResponse;
use crunch_rust_cache_core::wrapper::arguments_identity_blake3;
use crunch_rust_cache_core::wrapper::canonical_wrapper_action;
use crunch_rust_cache_core::wrapper::canonicalize_cargo_arguments_for_cache_key;
use crunch_rust_cache_core::wrapper::canonicalize_cargo_environment_for_cache_key;
use crunch_rust_cache_core::wrapper::canonicalize_cargo_inputs_for_cache_key;
use crunch_rust_cache_core::wrapper::canonicalize_cargo_outputs_for_cache_key;
use crunch_rust_cache_core::wrapper::canonicalize_dep_info_bytes;
use crunch_rust_cache_core::wrapper::classify_wrapper_request;
use crunch_rust_cache_core::wrapper::environment_identity_blake3;
use crunch_rust_cache_core::wrapper::infer_cargo_target_root;
use crunch_rust_cache_core::wrapper::parse_rustc_invocation;
use crunch_rust_cache_core::wrapper::relocalize_dep_info_bytes;
use crunch_rust_cache_core::wrapper::resolve_normalized_path;
use crunch_rust_cache_core::wrapper::rewrite_linker_arguments;
use crunch_rust_cache_core::wrapper::seal_wrapper_manifest;
use crunch_rust_cache_core::wrapper::seal_wrapper_receipt;
use crunch_rust_cache_core::wrapper::seal_wrapper_request;
use crunch_rust_cache_core::wrapper::synthesize_cargo_output_contracts;
use crunch_rust_cache_core::wrapper::synthesize_rustc_output_contracts;
use crunch_rust_cache_core::wrapper::validate_wrapper_manifest;
use crunch_rust_cache_core::wrapper::validate_wrapper_policy;
use crunch_rust_cache_core::wrapper::validate_wrapper_request;
use crunch_rust_cache_core::wrapper::validate_wrapper_response;
use crunch_store::StoreConfig;
use ed25519_dalek::SigningKey;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tempfile::Builder;

const FRAME_PREFIX_BYTES: usize = 8;
const READ_BUFFER_BYTES: usize = 65_536;
const EXTRA_EOF_READ_ITERATIONS: u64 = 2;
const MAX_STAGED_TREE_ENTRIES: usize = 1_024;
const EXIT_PROTOCOL_FAILURE: i32 = 70;
const EXIT_TIMEOUT: i32 = 124;
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
const SOCKET_MODE: u32 = 0o600;
const ACCEPT_POLL_MILLIS: u64 = 20;
const CHILD_POLL_MILLIS: u64 = 10;
const SOCKET_REQUEST_READ_TIMEOUT_MILLIS: u64 = 5_000;
const FRAME_SCHEMA_PREFIX_SCAN_BYTES: usize = 4_096;
const MAX_CC_LOOKUP_FRAME_BYTES: u64 = 65_536;
const MAX_POLICY_BYTES: u64 = 1_048_576;
const MAX_MANIFEST_BYTES: u64 = crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES;
const SIGNING_KEY_BYTES: usize = 32;
const SIGNING_KEY_HEX_BYTES: usize = 64;
const SYSTEMD_CREDENTIALS_DIRECTORY_ENV: &str = "CREDENTIALS_DIRECTORY";
const IROH_SECRET_KEY_CREDENTIAL_NAME: &str = "iroh-secret-key";
const STORE_PREFIX: &str = "/mantle/store";
const NIX_STORE_PREFIX: &str = "/nix/store";
const NIX_LD_SHARE_DIR: &str = "/run/current-system/sw/share/nix-ld";
const SYSTEM_LOADER_RO_BIND_DIRS: &[&str] = &["/lib", "/lib64", "/usr/lib", STORE_PREFIX];
const MAX_SYNTHESIZED_SOURCE_DEPTH: usize = 16;
const MAX_SYNTHESIZED_SOURCE_SCAN_ENTRIES: usize = 4_096;
const MAX_SYNTHESIZED_SIBLING_SOURCES: usize = 1_024;
const MAX_TRANSITIVE_DEP_CACHE_ENTRIES: usize = 16_384;
const MAX_TRANSITIVE_DEPS_PER_UNIT: usize = 1_024;
const WRAPPER_POLICY_ENV: &str = "MANTLE_RUST_CACHE_POLICY";
const WRAPPER_MANIFEST_ENV: &str = "MANTLE_RUSTC_MANIFEST";
const WRAPPER_MANIFEST_DIR_ENV: &str = "MANTLE_RUSTC_MANIFEST_DIR";
const WRAPPER_MANIFEST_REF_ENV: &str = "MANTLE_RUSTC_MANIFEST_REF";

/// Environment toggle (`1`/`true`/`yes`/`on`) enabling non-blocking write-behind
/// shared-CAS publication via [`AsyncPutQueue`].
pub const ASYNC_SHARED_PUBLISH_ENV: &str = "MANTLE_RUST_CACHE_ASYNC_SHARED_PUBLISH";

/// Optional environment override (`fewest-held` | `round-robin`) for compile-slot
/// scheduling fairness.
pub const SLOT_FAIRNESS_ENV: &str = "MANTLE_COMPILE_SLOT_FAIRNESS";

const ASYNC_SHARED_MIRROR_DIR: &str = "async-shared-mirror";
const ASYNC_SHARED_HOT_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
const ASYNC_SHARED_COLD_BUDGET_BYTES: u64 = 256 * 1024 * 1024;
const ASYNC_SHARED_MAX_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
const ASYNC_SHARED_MAX_QUEUED_ENTRIES: usize = 256;
const ASYNC_SHARED_MAX_QUEUED_BYTES: u64 = 32 * 1024 * 1024;
const ASYNC_SHARED_WORKER_THREADS: usize = 2;
const BWRAP_BASENAME: &str = "bwrap";
const CANONICAL_SANDBOX_UID: &str = "1000";
const CANONICAL_SANDBOX_GID: &str = "1000";

/// Canonical hostname pinned inside the isolated UTS namespace of the
/// production `bwrap` compiler sandbox.
pub const CANONICAL_SANDBOX_HOSTNAME: &str = "mantle-build";

/// Canonical deterministic environment defaults injected into the sandboxed
/// compiler process unless explicitly overridden by admitted request policy.
pub const CANONICAL_SANDBOX_ENV_DEFAULTS: &[(&str, &str)] = &[
    ("SOURCE_DATE_EPOCH", "1"),
    ("LC_ALL", "C"),
    ("LANG", "C"),
    ("TZ", "UTC"),
];
const RECEIPT_SUFFIX: &str = ".json";
const TEMP_SUFFIX: &str = ".tmp";
const DIRECTORY_IDENTITY_DOMAIN: &[u8] = b"mantle.rustc-wrapper.directory.v1";
const DIRECTORY_IDENTITY_SEPARATOR: u8 = 0;
const CASITA_ENVELOPE_INVALID: &str = "casita-envelope-invalid";
const CASITA_ROOT_MISSING: &str = "casita-root-missing";
const AR_CANONICALIZATION_FAILED_REASON_CODE: &str = "ar-canonicalization-failed";
const ARCHIVE_CANONICALIZATION_FAILED_REASON_CODE: &str = "archive-canonicalization-failed";
const ELF_CANONICALIZATION_FAILED_REASON_CODE: &str = "elf-canonicalization-failed";

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
pub enum Error {
    Bound(String),
    Core(String),
    Io { context: String, source: std::io::Error },
    Json { context: String, source: serde_json::Error },
    Policy(String),
    Process(String),
    Protocol(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bound(code) | Self::Core(code) | Self::Policy(code) | Self::Process(code) | Self::Protocol(code) => {
                formatter.write_str(code)
            }
            Self::Io { context, source } => write!(formatter, "{context}:{source}"),
            Self::Json { context, source } => write!(formatter, "{context}:{source}"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone)]
pub struct PublishedManifest {
    pub manifest: WrapperInvocationManifest,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct DaemonOptions {
    pub policy_path: PathBuf,
    pub state_dir: PathBuf,
    pub backend: crunch_store::StoreBackend,
    pub store_output_dir: PathBuf,
    pub receipt_dir: PathBuf,
    pub run_once: bool,
}

/// Optional runtime configuration layered over [`DaemonOptions`] for daemon
/// startup (CLI flags and environment toggles).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DaemonRuntimeConfig {
    /// When `true`, `publish_verified_compile` commits local staged outputs
    /// immediately and mirrors to shared CAS asynchronously via [`AsyncPutQueue`].
    /// When `false` (default), shared-CAS publication runs synchronously and fails
    /// closed before output commit on error.
    pub async_shared_publication: bool,
    /// Optional fairness override applied to `compile-slot-policy.json` when
    /// opening the daemon's [`slots::SlotAuthority`].
    pub slot_fairness_override: Option<SlotFairness>,
}

impl DaemonRuntimeConfig {
    /// Parse daemon runtime overrides from environment variables
    /// (`MANTLE_RUST_CACHE_ASYNC_SHARED_PUBLISH` and `MANTLE_COMPILE_SLOT_FAIRNESS`).
    pub fn from_env() -> Result<Self, Error> {
        let async_shared_publication =
            parse_async_shared_publish_flag(std::env::var(ASYNC_SHARED_PUBLISH_ENV).ok().as_deref());
        let slot_fairness_override = match std::env::var(SLOT_FAIRNESS_ENV) {
            Ok(raw) if !raw.trim().is_empty() => Some(parse_slot_fairness(&raw)?),
            _ => None,
        };
        Ok(Self {
            async_shared_publication,
            slot_fairness_override,
        })
    }
}

/// Parse an environment boolean toggle value for `MANTLE_RUST_CACHE_ASYNC_SHARED_PUBLISH`.
pub fn parse_async_shared_publish_flag(raw: Option<&str>) -> bool {
    matches!(raw.map(str::trim), Some("1" | "true" | "TRUE" | "yes" | "YES" | "on" | "ON"))
}

/// Parse a CLI or environment slot-fairness selector (`fewest-held` | `round-robin`).
pub fn parse_slot_fairness(raw: &str) -> Result<SlotFairness, Error> {
    match raw.trim() {
        "fewest-held" | "fewest_held" | "fewest-held-first" | "fewest_held_first" => Ok(SlotFairness::FewestHeldFirst),
        "round-robin" | "round_robin" => Ok(SlotFairness::RoundRobin),
        _ => Err(Error::Policy(format!("compile-slot-fairness-unknown:{raw}"))),
    }
}

/// Construct a default [`SlotPolicy`] using [`SlotFairness::FewestHeldFirst`].
pub fn default_slot_policy(total_slots: u32) -> SlotPolicy {
    let slots = total_slots.max(1);
    SlotPolicy {
        schema: SLOT_POLICY_SCHEMA.to_string(),
        total_slots: slots,
        per_build_max: slots,
        total_queue: slots.saturating_mul(16).max(32),
        per_build_queue: slots.saturating_mul(8).max(16),
        wait_timeout_ms: 60_000,
        fairness: SlotFairness::FewestHeldFirst,
    }
}

#[derive(Clone)]
struct SharedPublishTarget {
    cache: RustCache,
    policy_id: String,
    publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy,
    shared_policy: SharedRustCachePolicy,
    quorum_policy: Option<crunch_rust_cache::quorum::QuorumPromotionPolicy>,
    sources: Vec<Arc<dyn RustResultSource>>,
}

struct DaemonContext {
    policy: WrapperDaemonPolicy,
    cache: RustCache,
    local_policy: LocalCachePolicy,
    shared_policy: SharedRustCachePolicy,
    quorum_policy: Option<crunch_rust_cache::quorum::QuorumPromotionPolicy>,
    sources: Vec<Arc<dyn RustResultSource>>,
    receipt_dir: PathBuf,
    response_flushed: Option<Arc<dyn Fn() + Send + Sync>>,
    slots: Option<Arc<slots::SlotAuthority>>,
    rust_active: Mutex<u32>,
    async_shared_publication: bool,
    async_shared_queue: Option<Arc<AsyncPutQueue>>,
    transitive_dep_digests: Mutex<BTreeMap<String, Vec<(String, String)>>>,
}

#[derive(Debug)]
struct CompilerOutput {
    status: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    did_timeout: bool,
}

#[derive(Debug)]
struct AdmittedManifest {
    manifest: WrapperInvocationManifest,
    cache_action: crunch_rust_cache_core::RustUnitAction,
    stage_root: PathBuf,
    resolved_linker: Option<String>,
    bwrap_extra_ro_binds: Vec<String>,
    direct_and_transitive_deps: Vec<(String, String)>,
}

#[derive(Debug)]
struct VerifiedArtifacts {
    digests: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DirectoryEntryKind {
    Directory,
    File,
    Symlink,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DirectoryEntryFact {
    relative_path: Vec<u8>,
    kind: DirectoryEntryKind,
    mode: u32,
    size_bytes: u64,
    content_identity: Vec<u8>,
}

#[derive(Debug, Clone)]
struct PendingDirectory {
    path: PathBuf,
    depth: u32,
}

#[derive(Debug)]
struct ResponseFacts {
    disposition: WrapperDisposition,
    bypass_class: Option<WrapperBypassClass>,
    reason_codes: Vec<String>,
    compiler_status: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    artifact_commit_complete: bool,
    receipt_ref: Option<String>,
}

pub fn publish_manifest_to_registry(input_path: &Path, registry_dir: &Path) -> Result<PublishedManifest, Error> {
    assert!(!input_path.as_os_str().is_empty());
    assert!(!registry_dir.as_os_str().is_empty());
    let input = load_json_file::<WrapperInvocationManifestInput>(input_path, MAX_MANIFEST_BYTES, "manifest-input")?;
    let manifest = seal_wrapper_manifest(input).map_err(|error| Error::Core(String::from(error.code())))?;
    create_private_directory(registry_dir)?;
    let destination = registry_dir.join(format!("{}{RECEIPT_SUFFIX}", manifest.input.arguments_blake3));
    if destination.exists() {
        let existing =
            load_json_file::<WrapperInvocationManifest>(&destination, MAX_MANIFEST_BYTES, "existing-wrapper-manifest")?;
        if existing != manifest {
            return Err(Error::Protocol("rustc-wrapper-manifest-registry-collision".to_string()));
        }
        return Ok(PublishedManifest {
            manifest,
            path: destination,
        });
    }
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|source| Error::Json {
        context: "encode-wrapper-manifest".to_string(),
        source,
    })?;
    publish_immutable_bytes(registry_dir, &destination, &bytes, "wrapper-manifest")?;
    assert!(destination.is_file());
    Ok(PublishedManifest {
        manifest,
        path: destination,
    })
}

pub fn declared_input_digest_blake3(path: &Path, kind: DeclaredInputKind, limit_bytes: u64) -> Result<String, Error> {
    assert!(!path.as_os_str().is_empty());
    assert!(limit_bytes > 0);
    match kind {
        DeclaredInputKind::File => hash_procmacro_or_file_bounded(path, limit_bytes),
        DeclaredInputKind::Directory => hash_directory_bounded(path, limit_bytes),
    }
}

pub fn run_wrapper_from_environment() -> Result<i32, Error> {
    let process_arguments = std::env::args_os().collect::<Vec<_>>();
    let (compiler, arguments) = split_wrapper_arguments(&process_arguments)?;
    let Some(policy_path) = std::env::var_os(WRAPPER_POLICY_ENV).map(PathBuf::from) else {
        return run_direct_compiler(&compiler, &arguments);
    };
    let policy = load_policy_json_file::<WrapperDaemonPolicy>(&policy_path, MAX_POLICY_BYTES, "wrapper-policy")?;
    validate_wrapper_policy(&policy).map_err(|error| Error::Policy(String::from(error.code())))?;
    run_wrapper_with_loaded_policy(&policy, &compiler, &arguments)
}

fn run_wrapper_with_loaded_policy(
    policy: &WrapperDaemonPolicy,
    compiler: &OsString,
    raw_arguments: &[OsString],
) -> Result<i32, Error> {
    let arguments = match os_strings_to_strings(raw_arguments) {
        Ok(arguments) => arguments,
        Err(error) => return finish_client_failure_os(policy, compiler, raw_arguments, error),
    };
    if arguments.len() > crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARGUMENTS {
        return finish_client_failure_os(
            policy,
            compiler,
            raw_arguments,
            Error::Bound("rustc-wrapper-argument-count-invalid".to_string()),
        );
    }
    if crunch_rust_cache_core::wrapper::classify_argument_bypass(&arguments).is_some() {
        return run_direct_compiler(compiler, raw_arguments);
    }
    let request = match build_client_request(policy, compiler, arguments) {
        Ok(request) => request,
        Err(error) => return finish_client_failure_os(policy, compiler, raw_arguments, error),
    };
    let response = request_daemon(policy, &request);
    match response {
        Ok(response) => finish_client_response(policy, compiler, &request, response),
        Err(error) => finish_client_failure(policy, compiler, &request.input.arguments, error),
    }
}

pub fn run_daemon(options: DaemonOptions) -> Result<(), Error> {
    let runtime = DaemonRuntimeConfig::from_env()?;
    run_daemon_observed(options, runtime, None, None)
}

/// Run the cache daemon with an explicit [`DaemonRuntimeConfig`].
pub fn run_daemon_with_config(options: DaemonOptions, runtime: DaemonRuntimeConfig) -> Result<(), Error> {
    run_daemon_observed(options, runtime, None, None)
}

/// Observe listener admission and only a validated Rust response successfully
/// flushed to its client. Observers never affect the cache response frame.
pub fn run_daemon_with_response_observer(
    options: DaemonOptions,
    listener_started: Arc<dyn Fn() + Send + Sync>,
    response_flushed: Arc<dyn Fn() + Send + Sync>,
) -> Result<(), Error> {
    let runtime = DaemonRuntimeConfig::from_env()?;
    run_daemon_observed(options, runtime, Some(listener_started), Some(response_flushed))
}

fn run_daemon_observed(
    options: DaemonOptions,
    runtime: DaemonRuntimeConfig,
    listener_started: Option<Arc<dyn Fn() + Send + Sync>>,
    response_flushed: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<(), Error> {
    assert!(!options.policy_path.as_os_str().is_empty());
    assert!(!options.state_dir.as_os_str().is_empty());
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    install_shutdown_handlers()?;
    let mut context = open_daemon_context_with_config(&options, runtime)?;
    context.response_flushed = response_flushed;
    let context = Arc::new(context);
    let socket_path = context.policy.socket_path.clone();
    prepare_socket(&socket_path)?;
    let listener = UnixListener::bind(&socket_path).map_err(|source| Error::Io {
        context: "bind-daemon-socket".to_string(),
        source,
    })?;
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(SOCKET_MODE)).map_err(|source| Error::Io {
        context: "chmod-daemon-socket".to_string(),
        source,
    })?;
    listener.set_nonblocking(true).map_err(|source| Error::Io {
        context: "configure-daemon-socket".to_string(),
        source,
    })?;
    if let Some(listener_started) = listener_started {
        listener_started();
    }
    let result = serve_listener(&listener, Arc::clone(&context), options.run_once);
    drop(listener);
    remove_socket(&socket_path);
    if let Some(queue) = &context.async_shared_queue {
        queue.shutdown();
    }
    result
}

#[cfg(test)]
fn open_daemon_context(options: &DaemonOptions) -> Result<DaemonContext, Error> {
    open_daemon_context_with_config(options, DaemonRuntimeConfig::default())
}

fn open_daemon_context_with_config(
    options: &DaemonOptions,
    runtime: DaemonRuntimeConfig,
) -> Result<DaemonContext, Error> {
    let policy = load_policy_json_file::<WrapperDaemonPolicy>(&options.policy_path, MAX_POLICY_BYTES, "daemon-policy")?;
    validate_wrapper_policy(&policy).map_err(|error| Error::Policy(String::from(error.code())))?;
    assert!(!policy.policy_id.is_empty());
    assert!(policy.max_concurrency > 0);
    let store_config = StoreConfig::new(
        options.backend,
        options.state_dir.clone(),
        options.store_output_dir.clone(),
        STORE_PREFIX.to_string(),
    );
    store_config
        .preflight_backend_identity()
        .map_err(|error| Error::Process(format!("open-rust-cache:{error}")))?;
    create_private_directory(&options.state_dir)?;
    create_private_directory(&options.store_output_dir)?;
    create_private_directory(&options.receipt_dir)?;
    let cache = RustCache::open(store_config).map_err(|error| Error::Process(format!("open-rust-cache:{error}")))?;
    let (local_policy, shared_policy) = cache_policies(&policy)?;
    let quorum_policy = quorum_cli::load_optional_daemon_quorum_policy(&options.policy_path)?;
    let sources = open_result_sources(&policy)?;
    let slots = open_slot_authority(options, runtime.slot_fairness_override)?;
    let async_shared_queue = if runtime.async_shared_publication {
        let target = SharedPublishTarget {
            cache: cache.clone(),
            policy_id: policy.policy_id.clone(),
            publication: policy.publication.clone(),
            shared_policy: shared_policy.clone(),
            quorum_policy: quorum_policy.clone(),
            sources: sources.clone(),
        };
        Some(open_async_shared_queue(&options.state_dir, target)?)
    } else {
        None
    };
    assert_eq!(sources.len(), policy.result_sources.len());
    Ok(DaemonContext {
        policy,
        cache,
        local_policy,
        shared_policy,
        quorum_policy,
        sources,
        receipt_dir: options.receipt_dir.clone(),
        response_flushed: None,
        slots,
        rust_active: Mutex::new(0),
        async_shared_publication: runtime.async_shared_publication,
        async_shared_queue,
        transitive_dep_digests: Mutex::new(BTreeMap::new()),
    })
}

fn open_async_shared_queue(state_dir: &Path, target: SharedPublishTarget) -> Result<Arc<AsyncPutQueue>, Error> {
    let mirror_root = state_dir.join(ASYNC_SHARED_MIRROR_DIR);
    create_private_directory(&mirror_root)?;
    let pack_store = TieredPackStore::open(TieredPackConfig {
        hot_dir: mirror_root.join("hot"),
        hot_budget_bytes: ASYNC_SHARED_HOT_BUDGET_BYTES,
        cold_dir: Some(mirror_root.join("cold")),
        cold_budget_bytes: ASYNC_SHARED_COLD_BUDGET_BYTES,
        max_entry_bytes: ASYNC_SHARED_MAX_ENTRY_BYTES,
    })
    .map_err(|error| Error::Process(format!("open-async-shared-pack-store:{error}")))?;
    let mirror_hook: RemoteMirrorHook = Arc::new(move |_key: &str, payload: &[u8]| {
        let result: crunch_rust_cache_core::RustUnitResult =
            serde_json::from_slice(payload).map_err(|error| format!("decode-async-shared-result:{error}"))?;
        publish_shared_result_with_target(&target, &result).map_err(|error| error.to_string())
    });
    let queue = AsyncPutQueue::with_remote_mirror(
        Arc::new(pack_store),
        AsyncPutQueueConfig {
            max_queued_entries: ASYNC_SHARED_MAX_QUEUED_ENTRIES,
            max_queued_bytes: ASYNC_SHARED_MAX_QUEUED_BYTES,
            worker_threads: ASYNC_SHARED_WORKER_THREADS,
            backpressure: PutBackpressurePolicy::SyncFallback,
        },
        mirror_hook,
    )
    .map_err(|error| Error::Process(format!("open-async-shared-queue:{error}")))?;
    Ok(Arc::new(queue))
}

/// Derives the local and shared cache policies from the daemon policy.
fn cache_policies(policy: &WrapperDaemonPolicy) -> Result<(LocalCachePolicy, SharedRustCachePolicy), Error> {
    debug_assert!(!policy.policy_id.is_empty());
    debug_assert!(policy.max_concurrency > 0);
    let local_policy = LocalCachePolicy {
        schema: crunch_rust_cache_core::LOCAL_CACHE_POLICY_SCHEMA.to_string(),
        policy_id: format!("{}-local", policy.policy_id),
        reads_enabled: policy.local_reads_enabled,
        writes_enabled: policy.local_writes_enabled,
        execute_after_rejection: policy.failure_mode == WrapperFailureMode::FailOpen,
        max_candidates: u32::try_from(crunch_rust_cache_core::MAX_RESULT_CANDIDATES)
            .map_err(|_| Error::Bound("rustc-wrapper-candidate-count-unrepresentable".to_string()))?,
        max_tree_entries: crunch_rust_cache_core::MAX_TREE_ENTRIES,
        max_tree_depth: crunch_rust_cache_core::MAX_TREE_DEPTH,
        max_tree_bytes: policy.limits.artifact_bytes,
    };
    let shared_policy = SharedRustCachePolicy {
        schema: crunch_rust_cache::shared::SHARED_CACHE_POLICY_SCHEMA.to_string(),
        policy_id: format!("{}-shared", policy.policy_id),
        reads_enabled: policy.shared_reads_enabled,
        publishes_enabled: policy.shared_writes_enabled,
        offline: false,
        execute_after_rejection: policy.failure_mode == WrapperFailureMode::FailOpen,
        block_on_conflict: true,
        max_sources: u32::try_from(policy.result_sources.len())
            .map_err(|_| Error::Bound("rustc-wrapper-source-count-unrepresentable".to_string()))?,
        max_candidates: u32::try_from(crunch_rust_cache::shared::MAX_SHARED_CANDIDATES)
            .map_err(|_| Error::Bound("rustc-wrapper-shared-candidate-count-unrepresentable".to_string()))?,
        max_metadata_bytes: crunch_rust_cache::shared::MAX_SHARED_METADATA_BYTES,
        max_transfer_bytes: policy.limits.artifact_bytes,
        max_redirects: 0,
        max_retries: 0,
    };
    Ok((local_policy, shared_policy))
}

/// Opens the compile-slot authority when a slot policy is published beside the
/// daemon policy. A missing slot policy keeps slot admission disabled.
fn open_slot_authority(
    options: &DaemonOptions,
    fairness_override: Option<SlotFairness>,
) -> Result<Option<Arc<slots::SlotAuthority>>, Error> {
    let slot_policy_path = options.policy_path.with_file_name("compile-slot-policy.json");
    match fs::symlink_metadata(&slot_policy_path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(Error::Io {
                context: "stat-compile-slot-policy".to_string(),
                source,
            });
        }
    }
    let mut policy = load_policy_json_file::<SlotPolicy>(&slot_policy_path, MAX_POLICY_BYTES, "compile-slot-policy")?;
    if let Some(fairness) = fairness_override {
        policy.fairness = fairness;
    }
    Ok(Some(Arc::new(slots::SlotAuthority::new(policy)?)))
}

fn serve_listener(listener: &UnixListener, context: Arc<DaemonContext>, run_once: bool) -> Result<(), Error> {
    if context.slots.is_some() {
        return serve_multiplexed_listener(listener, context, run_once);
    }
    let worker_count = usize::try_from(context.policy.max_concurrency)
        .map_err(|_| Error::Bound("rustc-wrapper-concurrency-unrepresentable".to_string()))?;
    let (sender, receiver) = mpsc::sync_channel::<UnixStream>(worker_count);
    let receiver = Arc::new(Mutex::new(receiver));
    let mut workers = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let worker_context = Arc::clone(&context);
        let worker_receiver = Arc::clone(&receiver);
        workers.push(thread::spawn(move || worker_loop(worker_receiver, worker_context)));
    }
    let mut accepted_count = 0_u64;
    while !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _address)) => {
                sender
                    .send(stream)
                    .map_err(|_| Error::Protocol("rustc-wrapper-worker-channel-closed".to_string()))?;
                accepted_count = accepted_count
                    .checked_add(1)
                    .ok_or_else(|| Error::Bound("rustc-wrapper-accepted-count-overflow".to_string()))?;
                if run_once {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(ACCEPT_POLL_MILLIS));
            }
            Err(source) => {
                return Err(Error::Io {
                    context: "accept-daemon-client".to_string(),
                    source,
                });
            }
        }
    }
    drop(sender);
    for worker in workers {
        worker.join().map_err(|_| Error::Process("rustc-wrapper-worker-panicked".to_string()))??;
    }
    if run_once {
        assert!(accepted_count <= 1);
    }
    assert!(worker_count > 0);
    Ok(())
}

fn worker_loop(receiver: Arc<Mutex<mpsc::Receiver<UnixStream>>>, context: Arc<DaemonContext>) -> Result<(), Error> {
    while let Some(mut stream) = receive_stream(&receiver)? {
        if let Err(error) = handle_connection(&mut stream, &context) {
            if let Err(shutdown_error) = stream.shutdown(Shutdown::Both) {
                eprintln!("mantle-rust-cache-daemon:shutdown-client:{shutdown_error}");
            }
            eprintln!("mantle-rust-cache-daemon:{error}");
        }
    }
    assert!(!context.policy.policy_id.is_empty());
    assert!(context.policy.max_concurrency > 0);
    Ok(())
}

fn receive_stream(receiver: &Mutex<mpsc::Receiver<UnixStream>>) -> Result<Option<UnixStream>, Error> {
    let guard = receiver.lock().map_err(|_| Error::Process("rustc-wrapper-worker-lock-poisoned".to_string()))?;
    let stream = guard.recv().ok();
    assert!(!std::thread::panicking());
    Ok(stream)
}

fn serve_multiplexed_listener(
    listener: &UnixListener,
    context: Arc<DaemonContext>,
    run_once: bool,
) -> Result<(), Error> {
    let connection_headroom = context.slots.as_ref().map_or(0, |authority| authority.connection_limit());
    let worker_headroom = connection_headroom.saturating_add(context.policy.max_concurrency.saturating_mul(2));
    let max_workers = usize::try_from(worker_headroom)
        .map_err(|_| Error::Bound("rustc-wrapper-worker-limit-unrepresentable".to_string()))?;
    debug_assert!(max_workers > 0);
    debug_assert!(context.policy.max_concurrency > 0);
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::with_capacity(max_workers);
    while !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
        reap_finished_workers(&mut workers)?;
        match listener.accept() {
            Ok((mut stream, _)) => {
                if workers.len() >= max_workers {
                    shutdown_client(&mut stream);
                    continue;
                }
                let worker_context = Arc::clone(&context);
                workers.push(thread::spawn(move || {
                    serve_compile_client(&mut stream, &worker_context);
                }));
                if run_once {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(ACCEPT_POLL_MILLIS));
            }
            Err(source) => {
                return Err(Error::Io {
                    context: "compile-accept".into(),
                    source,
                });
            }
        }
    }
    for worker in workers {
        worker.join().map_err(|_| Error::Process("compile-worker-panicked".into()))?;
    }
    Ok(())
}

/// Joins the compile workers that already finished so the pool stays bounded.
fn reap_finished_workers(workers: &mut Vec<thread::JoinHandle<()>>) -> Result<(), Error> {
    let mut index = 0;
    while index < workers.len() {
        if workers[index].is_finished() {
            workers.swap_remove(index).join().map_err(|_| Error::Process("compile-worker-panicked".into()))?;
        } else {
            index += 1;
        }
    }
    Ok(())
}

/// Serves one accepted compile connection on its own worker.
fn serve_compile_client(stream: &mut UnixStream, context: &DaemonContext) {
    if let Err(error) = handle_connection(stream, context) {
        shutdown_client(stream);
        eprintln!("mantle-rust-cache-daemon:{error}");
    }
}

/// Closes a client connection that the daemon will not serve.
fn shutdown_client(stream: &mut UnixStream) {
    if let Err(shutdown_error) = stream.shutdown(Shutdown::Both) {
        eprintln!("mantle-rust-cache-daemon:shutdown-client:{shutdown_error}");
    }
}

struct RustExecutionPermit<'a>(&'a Mutex<u32>);
impl Drop for RustExecutionPermit<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.0.lock() {
            *active = active.saturating_sub(1);
        }
    }
}

fn rust_execution_permit(context: &DaemonContext) -> Result<RustExecutionPermit<'_>, Error> {
    let started = std::time::Instant::now();
    let mut active = context.rust_active.lock().map_err(|_| Error::Process("rust-execution-lock".into()))?;
    while *active >= context.policy.max_concurrency {
        drop(active);
        if started.elapsed().as_millis() >= u128::from(context.policy.limits.elapsed_millis) {
            return Err(Error::Bound("rust-execution-capacity-timeout".into()));
        }
        thread::sleep(Duration::from_millis(ACCEPT_POLL_MILLIS));
        active = context.rust_active.lock().map_err(|_| Error::Process("rust-execution-lock".into()))?;
    }
    *active += 1;
    debug_assert!(*active <= context.policy.max_concurrency);
    Ok(RustExecutionPermit(&context.rust_active))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispatchedSchema {
    Cc,
    Slot,
    Wrapper,
}

#[derive(serde::Deserialize)]
struct SchemaHeaderProbe {
    schema: String,
}

fn classify_schema_name(schema: &str) -> Result<DispatchedSchema, Error> {
    if schema == cc::CC_PROTOCOL_SCHEMA {
        Ok(DispatchedSchema::Cc)
    } else if schema == slots::SLOT_ACQUIRE_SCHEMA {
        Ok(DispatchedSchema::Slot)
    } else if schema == WRAPPER_REQUEST_SCHEMA {
        Ok(DispatchedSchema::Wrapper)
    } else {
        Err(Error::Protocol("rustc-wrapper-request-schema-unsupported".to_string()))
    }
}

/// Pure bounded JSON prefix scanner that extracts a top-level `"schema": "<value>"`
/// string from the first `FRAME_SCHEMA_PREFIX_SCAN_BYTES` bytes of an incoming
/// frame WITHOUT allocating a `serde_json::Value` DOM or reading past 4 KiB.
fn extract_top_level_schema_prefix(prefix: &[u8]) -> Option<String> {
    let mut index = skip_json_ws(prefix, 0);
    if prefix.get(index) != Some(&b'{') {
        return None;
    }
    index += 1;
    loop {
        index = skip_json_ws(prefix, index);
        match prefix.get(index)? {
            b'}' => return None,
            b'"' => {}
            _ => return None,
        }
        let (key, next_idx) = parse_json_simple_string(prefix, index)?;
        index = skip_json_ws(prefix, next_idx);
        if prefix.get(index) != Some(&b':') {
            return None;
        }
        index = skip_json_ws(prefix, index + 1);
        if key == "schema" {
            let (value, _) = parse_json_simple_string(prefix, index)?;
            return Some(value);
        }
        index = skip_json_value(prefix, index)?;
        index = skip_json_ws(prefix, index);
        match prefix.get(index)? {
            b',' => index += 1,
            b'}' => return None,
            _ => return None,
        }
    }
}

fn skip_json_value(bytes: &[u8], start: usize) -> Option<usize> {
    let &first = bytes.get(start)?;
    match first {
        b'"' => skip_json_string(bytes, start),
        b'{' | b'[' => {
            let mut depth = 1usize;
            let mut index = start + 1;
            while index < bytes.len() {
                match bytes[index] {
                    b'"' => index = skip_json_string(bytes, index)?,
                    b'{' | b'[' => {
                        depth = depth.checked_add(1)?;
                        index += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        index += 1;
                        if depth == 0 {
                            return Some(index);
                        }
                    }
                    _ => index += 1,
                }
            }
            None
        }
        _ => {
            let mut index = start;
            while let Some(&b) = bytes.get(index) {
                if matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                index += 1;
            }
            if index > start { Some(index) } else { None }
        }
    }
}

fn skip_json_ws(bytes: &[u8], mut index: usize) -> usize {
    while let Some(&b) = bytes.get(index) {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            index += 1;
        } else {
            break;
        }
    }
    index
}

fn skip_json_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index = index.checked_add(2)?,
            b'"' => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

fn parse_json_simple_string(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    let end = skip_json_string(bytes, start)?;
    let decoded = serde_json::from_slice::<String>(&bytes[start..end]).ok()?;
    Some((decoded, end))
}

fn read_dispatched_frame(
    reader: &mut impl Read,
    max_wrapper_bytes: u64,
    max_slot_bytes: u64,
    max_cc_bytes: u64,
) -> Result<(DispatchedSchema, Vec<u8>), Error> {
    let mut prefix = [0_u8; FRAME_PREFIX_BYTES];
    reader.read_exact(&mut prefix).map_err(|source| Error::Io {
        context: "read-protocol-frame-prefix".to_string(),
        source,
    })?;
    let length_bytes = u64::from_be_bytes(prefix);
    let max_any = max_wrapper_bytes.max(max_slot_bytes).max(max_cc_bytes);
    if length_bytes == 0 || length_bytes > max_any {
        return Err(Error::Bound("rustc-wrapper-frame-size-invalid".to_string()));
    }
    let total_len =
        usize::try_from(length_bytes).map_err(|_| Error::Bound("rustc-wrapper-frame-size-invalid".to_string()))?;
    let head_len = total_len.min(FRAME_SCHEMA_PREFIX_SCAN_BYTES);
    let mut bytes = vec![0_u8; head_len];
    reader.read_exact(&mut bytes).map_err(|source| Error::Io {
        context: "read-protocol-frame-body".to_string(),
        source,
    })?;
    let schema_name = if total_len <= FRAME_SCHEMA_PREFIX_SCAN_BYTES {
        serde_json::from_slice::<SchemaHeaderProbe>(&bytes)
            .map_err(|source| Error::Json {
                context: "decode-protocol-frame-schema".to_string(),
                source,
            })?
            .schema
    } else {
        extract_top_level_schema_prefix(&bytes)
            .ok_or_else(|| Error::Bound("rustc-wrapper-frame-schema-prefix-invalid".to_string()))?
    };
    let kind = classify_schema_name(&schema_name)?;
    let operation_limit = match kind {
        DispatchedSchema::Wrapper => max_wrapper_bytes,
        DispatchedSchema::Slot => max_slot_bytes,
        DispatchedSchema::Cc => max_cc_bytes,
    };
    if length_bytes > operation_limit {
        return Err(Error::Bound("rustc-wrapper-frame-size-invalid".to_string()));
    }
    if total_len > head_len {
        bytes.resize(total_len, 0);
        reader.read_exact(&mut bytes[head_len..]).map_err(|source| Error::Io {
            context: "read-protocol-frame-body".to_string(),
            source,
        })?;
    }
    assert_eq!(bytes.len(), total_len);
    Ok((kind, bytes))
}

fn handle_connection(stream: &mut UnixStream, context: &DaemonContext) -> Result<(), Error> {
    assert!(context.policy.limits.elapsed_millis > 0);
    let request_io_timeout =
        Some(Duration::from_millis(context.policy.limits.elapsed_millis.min(SOCKET_REQUEST_READ_TIMEOUT_MILLIS)));
    stream.set_read_timeout(request_io_timeout).map_err(|source| Error::Io {
        context: "set-client-read-timeout".to_string(),
        source,
    })?;
    stream.set_write_timeout(request_io_timeout).map_err(|source| Error::Io {
        context: "set-client-write-timeout".to_string(),
        source,
    })?;
    let peer_uid = peer_uid(stream)?;
    if context.policy.allowed_peer_uids.binary_search(&peer_uid).is_err() {
        return Err(Error::Protocol("rustc-wrapper-peer-uid-rejected".to_string()));
    }
    assert!(context.policy.allowed_peer_uids.binary_search(&peer_uid).is_ok());
    // SAFETY: `geteuid()` is a standard POSIX query with no memory safety preconditions.
    let daemon_uid = unsafe { libc::geteuid() };
    let allow_cc_publish = cc::cc_client_publish_allowed(
        &context.policy.allowed_peer_uids,
        daemon_uid,
        peer_uid,
        context.policy.allow_cc_client_publish_multi_uid,
    );
    let cc_frame_limit = if allow_cc_publish && context.policy.local_writes_enabled {
        cc::MAX_CC_FRAME_BYTES
    } else {
        MAX_CC_LOOKUP_FRAME_BYTES
    };
    let (schema_kind, frame_bytes) =
        read_dispatched_frame(stream, context.policy.max_request_bytes, slots::SLOT_FRAME_BYTES, cc_frame_limit)?;
    match schema_kind {
        DispatchedSchema::Cc => {
            let request = serde_json::from_slice::<cc::Request>(&frame_bytes).map_err(|source| Error::Json {
                context: "cc-request".into(),
                source,
            })?;
            return cc::serve(
                stream,
                &context.cache,
                cc::CacheAccess {
                    reads: context.policy.local_reads_enabled,
                    writes: context.policy.local_writes_enabled,
                    allow_client_publish: allow_cc_publish,
                },
                request,
            );
        }
        DispatchedSchema::Slot => {
            let request =
                serde_json::from_slice::<slots::SlotAcquireRequest>(&frame_bytes).map_err(|source| Error::Json {
                    context: "slot-request".into(),
                    source,
                })?;
            let authority = context.slots.as_ref().ok_or_else(|| Error::Policy("compile-slots-disabled".into()))?;
            return authority.handle_connection(stream, request);
        }
        DispatchedSchema::Wrapper => {}
    }
    let request = serde_json::from_slice::<WrapperRequest>(&frame_bytes).map_err(|source| Error::Json {
        context: "wrapper-request".into(),
        source,
    })?;
    validate_wrapper_request(&request).map_err(|error| Error::Core(String::from(error.code())))?;
    let _permit = rust_execution_permit(context)?;
    let response = handle_request(context, &request)?;
    validate_wrapper_response(&response, context.policy.max_response_bytes)
        .map_err(|error| Error::Core(String::from(error.code())))?;
    write_frame(stream, &response, context.policy.max_response_bytes)?;
    stream.flush().map_err(|source| Error::Io {
        context: "flush-daemon-response".to_string(),
        source,
    })?;
    if let Some(response_flushed) = &context.response_flushed {
        response_flushed();
    }
    assert_eq!(response.request_ref, request.request_ref);
    Ok(())
}

fn handle_request(context: &DaemonContext, request: &WrapperRequest) -> Result<WrapperResponse, Error> {
    assert!(!request.request_ref.is_empty());
    assert!(!context.policy.policy_id.is_empty());
    let manifest = match load_request_manifest(request) {
        Ok(manifest) => manifest,
        Err(_error) => {
            let decision = crunch_rust_cache_core::wrapper::failure_decision(
                context.policy.failure_mode,
                WrapperBypassClass::ManifestInvalid,
            );
            return decision_response(context, request, None, decision);
        }
    };
    let admitted = admit_request(context, request, manifest.as_ref())?;
    let admitted = match admitted {
        Ok(admitted) => admitted,
        Err(decision) => return decision_response(context, request, manifest.as_ref(), decision),
    };
    let stage_root = admitted.stage_root.clone();
    let result = execute_admitted_request(context, request, &admitted);
    let cleanup_result = remove_tree_if_exists(&stage_root);
    match (result, cleanup_result) {
        (Ok(response), Ok(())) => Ok(response),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(cleanup_error)) | (Err(_), Err(cleanup_error)) => Err(cleanup_error),
    }
}

fn admit_request(
    context: &DaemonContext,
    request: &WrapperRequest,
    manifest: Option<&WrapperInvocationManifest>,
) -> Result<Result<AdmittedManifest, WrapperDecision>, Error> {
    assert!(!request.request_ref.is_empty());
    assert!(!context.policy.policy_id.is_empty());
    let Some(manifest) = manifest else {
        if let Some(bypass) = crunch_rust_cache_core::wrapper::classify_argument_bypass(&request.input.arguments) {
            return Ok(Err(WrapperDecision::Bypass(bypass)));
        }
        if context.policy.synthesize_cargo_contracts {
            return admit_synthesized_cargo_request(context, request);
        }
        let decision = classify_wrapper_request(request, None, &context.policy, None);
        return Ok(Err(decision));
    };
    let failure_class = verify_manifest_runtime(context, request, manifest)?;
    let facts = CurrentManifestFacts {
        manifest_ref_matches: request.input.expected_manifest_ref.as_deref() == Some(manifest.manifest_ref.as_str()),
        compiler_matches: request.input.real_compiler_path == manifest.input.real_compiler_path,
        arguments_match: arguments_identity_blake3(&request.input.arguments).ok().as_ref()
            == Some(&manifest.input.arguments_blake3),
        environment_matches: environment_identity_blake3(&request.input.admitted_environment).ok().as_ref()
            == Some(&manifest.input.environment_blake3),
        working_directory_matches: request.input.working_directory == manifest.input.working_directory,
        inputs_verified: failure_class.is_none(),
        outputs_admissible: outputs_are_admissible(&context.policy, &manifest.input.output_contracts),
        enforcement_available: enforcement_is_available(&context.policy),
        failure_class,
    };
    let decision = classify_wrapper_request(request, Some(manifest), &context.policy, Some(&facts));
    if decision != WrapperDecision::StrongEligible {
        return Ok(Err(decision));
    }
    let stage_root = stage_root_for_request(request, &manifest.input.output_contracts)?;
    assert!(!path_entry_exists(&stage_root));
    Ok(Ok(AdmittedManifest {
        cache_action: manifest.input.action.clone(),
        manifest: manifest.clone(),
        stage_root,
        resolved_linker: None,
        bwrap_extra_ro_binds: Vec::new(),
        direct_and_transitive_deps: Vec::new(),
    }))
}

fn resolve_linker_path(raw_linker: &str, admitted_path: Option<&str>) -> Option<PathBuf> {
    if raw_linker.is_empty() || raw_linker.contains('\0') {
        return None;
    }
    let path = PathBuf::from(raw_linker);
    let located = if !path.is_absolute() && path.components().count() == 1 {
        let search = admitted_path.map(OsString::from).or_else(|| std::env::var_os("PATH"))?;
        std::env::split_paths(&search).map(|dir| dir.join(&path)).find(|candidate| candidate.is_file())?
    } else {
        path
    };
    let canonical = fs::canonicalize(&located).unwrap_or(located);
    let meta = fs::symlink_metadata(&canonical).ok()?;
    if meta.file_type().is_file() && (meta.permissions().mode() & 0o111 != 0) {
        Some(canonical)
    } else {
        None
    }
}

fn resolve_synthesized_crate_root(
    source_path: &Path,
    admitted_env: &BTreeMap<String, String>,
    readable_roots: &[String],
) -> Option<PathBuf> {
    if let Some(manifest_dir) = admitted_env.get("CARGO_MANIFEST_DIR")
        && path_is_within_roots(manifest_dir, readable_roots)
    {
        let dir_path = PathBuf::from(manifest_dir);
        if dir_path.is_dir() && source_path.starts_with(&dir_path) {
            return Some(dir_path);
        }
    }
    let parent = source_path.parent()?;
    if let Some(grandparent) = parent.parent()
        && let Some(gp_text) = grandparent.to_str()
        && path_is_within_roots(gp_text, readable_roots)
        && grandparent.join("Cargo.toml").is_file()
    {
        return Some(grandparent.to_path_buf());
    }
    Some(parent.to_path_buf())
}

fn lookup_recorded_transitive_deps(context: &DaemonContext, artifact_digest: &str) -> Vec<(String, String)> {
    context
        .transitive_dep_digests
        .lock()
        .ok()
        .and_then(|map| map.get(artifact_digest).cloned())
        .unwrap_or_default()
}

fn record_unit_transitive_deps(context: &DaemonContext, verified_digests: &[String], deps: &[(String, String)]) {
    if verified_digests.is_empty() || deps.is_empty() {
        return;
    }
    let Ok(mut map) = context.transitive_dep_digests.lock() else {
        return;
    };
    for digest in verified_digests {
        if map.len() >= MAX_TRANSITIVE_DEP_CACHE_ENTRIES && !map.contains_key(digest) {
            if let Some(first_key) = map.keys().next().cloned() {
                map.remove(&first_key);
            }
        }
        map.insert(digest.clone(), deps.to_vec());
    }
}

fn admit_synthesized_cargo_request(
    context: &DaemonContext,
    request: &WrapperRequest,
) -> Result<Result<AdmittedManifest, WrapperDecision>, Error> {
    let fail = |class: WrapperBypassClass| {
        Ok(Err(crunch_rust_cache_core::wrapper::failure_decision(context.policy.failure_mode, class)))
    };
    let Ok(parsed) = parse_rustc_invocation(&request.input.arguments) else {
        return fail(WrapperBypassClass::OutputContractUnsupported);
    };
    let Ok(expected_outputs) = synthesize_rustc_output_contracts(
        &parsed,
        &request.input.working_directory,
        context.policy.limits.artifact_bytes,
    ) else {
        return fail(WrapperBypassClass::OutputContractUnsupported);
    };
    if expected_outputs != request.input.output_contracts {
        return fail(WrapperBypassClass::OutputContractUnsupported);
    }
    let replace_existing = should_replace_existing_outputs(&context.policy, request);
    if !outputs_are_admissible_with_replace(&context.policy, &expected_outputs, replace_existing) {
        return fail(WrapperBypassClass::OutputContractUnsupported);
    }
    if !enforcement_is_available(&context.policy) {
        return fail(WrapperBypassClass::EnforcementUnavailable);
    }
    if !path_is_within_roots(&request.input.working_directory, &context.policy.readable_roots) {
        return fail(WrapperBypassClass::InputOutOfRoot);
    }
    if !path_is_within_roots(&request.input.real_compiler_path, &context.policy.readable_roots) {
        return fail(WrapperBypassClass::InputOutOfRoot);
    }
    let Some(raw_source) = &parsed.source_file else {
        return fail(WrapperBypassClass::InputMissing);
    };
    let Ok(source_path) = resolve_host_input_path(&request.input.working_directory, raw_source) else {
        return fail(WrapperBypassClass::InputOutOfRoot);
    };
    let Some(source_text) = source_path.to_str().map(str::to_string) else {
        return fail(WrapperBypassClass::InputUnclassified);
    };
    if !path_is_within_roots(&source_text, &context.policy.readable_roots) {
        return fail(WrapperBypassClass::InputOutOfRoot);
    }
    let compiler_limit = crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES;
    let Ok(compiler_digest) = hash_file_bounded(Path::new(&request.input.real_compiler_path), compiler_limit) else {
        return fail(WrapperBypassClass::InputMissing);
    };
    let Ok(source_digest) = hash_file_bounded(&source_path, context.policy.limits.artifact_bytes) else {
        return fail(WrapperBypassClass::InputMissing);
    };
    let mut declared_inputs = vec![
        DeclaredInput {
            role: "compiler".to_string(),
            path: request.input.real_compiler_path.clone(),
            kind: DeclaredInputKind::File,
            digest_blake3: compiler_digest.clone(),
        },
        DeclaredInput {
            role: "source".to_string(),
            path: source_text.clone(),
            kind: DeclaredInputKind::File,
            digest_blake3: source_digest.clone(),
        },
        DeclaredInput {
            role: "sysroot".to_string(),
            path: request.input.real_compiler_path.clone(),
            kind: DeclaredInputKind::File,
            digest_blake3: compiler_digest.clone(),
        },
    ];
    let mut seen_extra_paths = BTreeSet::new();
    seen_extra_paths.insert(source_text);

    // Resolve external linker when linking bin / proc-macro / dylib / cdylib so
    // bare `-C linker=cc` or default `cc` works inside `bwrap` and is bound into
    // the cache key.
    let resolved_linker = if parsed.invokes_linker() {
        let raw_linker = parsed.linker.as_deref().unwrap_or("cc");
        let Some(linker_path) =
            resolve_linker_path(raw_linker, request.input.admitted_environment.get("PATH").map(String::as_str))
        else {
            return fail(WrapperBypassClass::InputMissing);
        };
        let Some(linker_text) = linker_path.to_str().map(str::to_string) else {
            return fail(WrapperBypassClass::InputUnclassified);
        };
        if !path_is_within_roots(&linker_text, &context.policy.readable_roots) {
            return fail(WrapperBypassClass::InputOutOfRoot);
        }
        let Ok(linker_digest) = hash_file_bounded(&linker_path, compiler_limit) else {
            return fail(WrapperBypassClass::InputMissing);
        };
        declared_inputs.push(DeclaredInput {
            role: "linker".to_string(),
            path: linker_text.clone(),
            kind: DeclaredInputKind::File,
            digest_blake3: linker_digest,
        });
        Some(linker_text)
    } else {
        None
    };

    let resolved_out_dir = parsed
        .out_dir
        .as_deref()
        .and_then(|out_dir| resolve_host_input_path(&request.input.working_directory, out_dir).ok());
    let crate_root = resolve_synthesized_crate_root(
        &source_path,
        &request.input.admitted_environment,
        &context.policy.readable_roots,
    );
    let sibling_sources = match collect_synthesized_tree_files(
        crate_root.as_deref().unwrap_or(&source_path),
        &context.policy.readable_roots,
        SynthesizedTreeScanOptions {
            excluded_file: Some(&source_path),
            excluded_dir: resolved_out_dir.as_deref(),
            rust_only: false,
            max_depth: MAX_SYNTHESIZED_SOURCE_DEPTH,
            max_scan_entries: MAX_SYNTHESIZED_SOURCE_SCAN_ENTRIES,
            max_files: MAX_SYNTHESIZED_SIBLING_SOURCES,
        },
    ) {
        Ok(paths) => paths,
        Err(Error::Policy(code)) if code.ends_with("-out-of-root") || code.ends_with("-escape") => {
            return fail(WrapperBypassClass::InputOutOfRoot);
        }
        Err(_) => return fail(WrapperBypassClass::InputUnclassified),
    };
    for (sibling_idx, sibling_path) in sibling_sources.iter().enumerate() {
        let Some(sibling_text) = sibling_path.to_str().map(str::to_string) else {
            return fail(WrapperBypassClass::InputUnclassified);
        };
        if !path_is_within_roots(&sibling_text, &context.policy.readable_roots) {
            return fail(WrapperBypassClass::InputOutOfRoot);
        }
        if !seen_extra_paths.insert(sibling_text.clone()) {
            continue;
        }
        let Ok(digest) = hash_file_bounded(sibling_path, context.policy.limits.artifact_bytes) else {
            return fail(WrapperBypassClass::InputMissing);
        };
        declared_inputs.push(DeclaredInput {
            role: format!("source-sibling-{sibling_idx}"),
            path: sibling_text,
            kind: DeclaredInputKind::File,
            digest_blake3: digest,
        });
        if declared_inputs.len() >= crunch_rust_cache_core::wrapper::MAX_WRAPPER_INPUTS {
            return fail(WrapperBypassClass::InputUnclassified);
        }
    }

    // Bind and hash `OUT_DIR` files generated by `build.rs` when `OUT_DIR` is
    // present in `admitted_environment`.
    if let Some(out_dir_env) = request.input.admitted_environment.get("OUT_DIR") {
        let Ok(resolved_build_out) = resolve_host_input_path(&request.input.working_directory, out_dir_env) else {
            return fail(WrapperBypassClass::InputOutOfRoot);
        };
        let Some(build_out_text) = resolved_build_out.to_str() else {
            return fail(WrapperBypassClass::InputUnclassified);
        };
        if !path_is_within_roots(build_out_text, &context.policy.readable_roots) {
            return fail(WrapperBypassClass::InputOutOfRoot);
        }
        if resolved_build_out.is_dir() {
            let out_files = match collect_synthesized_tree_files(
                &resolved_build_out,
                &context.policy.readable_roots,
                SynthesizedTreeScanOptions {
                    excluded_file: None,
                    excluded_dir: None,
                    rust_only: false,
                    max_depth: MAX_SYNTHESIZED_SOURCE_DEPTH,
                    max_scan_entries: MAX_SYNTHESIZED_SOURCE_SCAN_ENTRIES,
                    max_files: MAX_SYNTHESIZED_SIBLING_SOURCES,
                },
            ) {
                Ok(paths) => paths,
                Err(Error::Policy(code)) if code.ends_with("-out-of-root") || code.ends_with("-escape") => {
                    return fail(WrapperBypassClass::InputOutOfRoot);
                }
                Err(_) => return fail(WrapperBypassClass::InputUnclassified),
            };
            for (out_idx, out_path) in out_files.iter().enumerate() {
                let Some(out_text) = out_path.to_str().map(str::to_string) else {
                    return fail(WrapperBypassClass::InputUnclassified);
                };
                if !seen_extra_paths.insert(out_text.clone()) {
                    continue;
                }
                let Ok(digest) = hash_file_bounded(out_path, context.policy.limits.artifact_bytes) else {
                    return fail(WrapperBypassClass::InputMissing);
                };
                declared_inputs.push(DeclaredInput {
                    role: format!("out-dir-{out_idx}"),
                    path: out_text,
                    kind: DeclaredInputKind::File,
                    digest_blake3: digest,
                });
                if declared_inputs.len() >= crunch_rust_cache_core::wrapper::MAX_WRAPPER_INPUTS {
                    return fail(WrapperBypassClass::InputUnclassified);
                }
            }
        }
    }

    let self_destinations: BTreeSet<&str> = expected_outputs.iter().map(|c| c.destination_path.as_str()).collect();
    let mut dependency_artifacts = Vec::new();
    let mut direct_and_transitive_set: BTreeSet<(String, String)> = BTreeSet::new();
    for (idx, extern_arg) in parsed.extern_files.iter().enumerate() {
        let Ok(resolved) = resolve_host_input_path(&request.input.working_directory, &extern_arg.path) else {
            return fail(WrapperBypassClass::InputOutOfRoot);
        };
        let Some(ext_text) = resolved.to_str().map(str::to_string) else {
            return fail(WrapperBypassClass::InputUnclassified);
        };
        if !path_is_within_roots(&ext_text, &context.policy.readable_roots) {
            return fail(WrapperBypassClass::InputOutOfRoot);
        }
        if !seen_extra_paths.insert(ext_text.clone()) {
            continue;
        }
        let Ok(digest) = hash_procmacro_or_file_bounded(&resolved, context.policy.limits.artifact_bytes) else {
            return fail(WrapperBypassClass::InputMissing);
        };
        dependency_artifacts.push(crunch_rust_cache_core::RustArtifactIdentity {
            role: "extern".to_string(),
            name: extern_arg.crate_name.clone(),
            digest_blake3: digest.clone(),
        });
        if direct_and_transitive_set.len() < MAX_TRANSITIVE_DEPS_PER_UNIT {
            direct_and_transitive_set.insert((extern_arg.crate_name.clone(), digest.clone()));
            for transitive in lookup_recorded_transitive_deps(context, &digest) {
                if direct_and_transitive_set.len() >= MAX_TRANSITIVE_DEPS_PER_UNIT {
                    break;
                }
                direct_and_transitive_set.insert(transitive);
            }
        }
        declared_inputs.push(DeclaredInput {
            role: format!("extern-{idx}"),
            path: ext_text,
            kind: DeclaredInputKind::File,
            digest_blake3: digest,
        });
    }

    // Per-crate `-L native=<dir>` libraries (e.g. `aws-lc-sys` static `.a` libs)
    // are deterministic crate inputs and MUST be hashed into the cache key.
    let mut native_idx = 0usize;
    for native_dir in &parsed.native_search_paths {
        let Ok(resolved_dir) = resolve_host_input_path(&request.input.working_directory, native_dir) else {
            return fail(WrapperBypassClass::InputOutOfRoot);
        };
        let Some(dir_text) = resolved_dir.to_str() else {
            return fail(WrapperBypassClass::InputUnclassified);
        };
        if !path_is_within_roots(dir_text, &context.policy.readable_roots) {
            return fail(WrapperBypassClass::InputOutOfRoot);
        }
        let Ok(entries) = read_directory_entries(&resolved_dir, crunch_rust_cache_core::wrapper::MAX_WRAPPER_INPUTS)
        else {
            continue;
        };
        for entry in entries {
            let entry_path = entry.path();
            let Some(entry_text) = entry_path.to_str().map(str::to_string) else {
                continue;
            };
            if self_destinations.contains(entry_text.as_str()) {
                continue;
            }
            let is_native_lib = entry_path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| matches!(ext, "a" | "so" | "dylib" | "rlib" | "o"));
            if !is_native_lib || !seen_extra_paths.insert(entry_text.clone()) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let Ok(digest) = hash_file_bounded(&entry_path, context.policy.limits.artifact_bytes) else {
                return fail(WrapperBypassClass::InputUnclassified);
            };
            declared_inputs.push(DeclaredInput {
                role: format!("native-search-{native_idx}"),
                path: entry_text,
                kind: DeclaredInputKind::File,
                digest_blake3: digest,
            });
            native_idx += 1;
            if declared_inputs.len() >= crunch_rust_cache_core::wrapper::MAX_WRAPPER_INPUTS {
                return fail(WrapperBypassClass::InputUnclassified);
            }
        }
    }

    // Shared `-L dependency=<dir>` artifacts are mounted read-only inside `bwrap`
    // so `rustc` can resolve transitive crates, without hashing unrelated
    // parallel sibling crates into the cache key.
    let mut bwrap_extra_ro_binds = Vec::new();
    for search_dir in &parsed.search_paths {
        let Ok(resolved_dir) = resolve_host_input_path(&request.input.working_directory, search_dir) else {
            return fail(WrapperBypassClass::InputOutOfRoot);
        };
        let Some(dir_text) = resolved_dir.to_str() else {
            return fail(WrapperBypassClass::InputUnclassified);
        };
        if !path_is_within_roots(dir_text, &context.policy.readable_roots) {
            return fail(WrapperBypassClass::InputOutOfRoot);
        }
        let Ok(entries) = read_directory_entries(&resolved_dir, crunch_rust_cache_core::wrapper::MAX_WRAPPER_INPUTS)
        else {
            continue;
        };
        for entry in entries {
            let entry_path = entry.path();
            let Some(entry_text) = entry_path.to_str().map(str::to_string) else {
                continue;
            };
            if self_destinations.contains(entry_text.as_str()) {
                continue;
            }
            let is_dep_artifact = entry_path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| matches!(ext, "rlib" | "rmeta" | "so" | "dylib" | "a"));
            if !is_dep_artifact || !seen_extra_paths.insert(entry_text.clone()) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            bwrap_extra_ro_binds.push(entry_text);
        }
    }

    let Ok(arguments_blake3) = arguments_identity_blake3(&request.input.arguments) else {
        return fail(WrapperBypassClass::ManifestInvalid);
    };
    let Ok(environment_blake3) = environment_identity_blake3(&request.input.admitted_environment) else {
        return fail(WrapperBypassClass::ManifestInvalid);
    };
    let crate_name = parsed.crate_name.clone().unwrap_or_else(|| "crate".to_string());
    let target_kind = if parsed.is_test {
        "test"
    } else {
        parsed.crate_types.first().map_or("bin", |ct| ct.as_str())
    }
    .to_string();
    let host_triple = early_cutoff::default_host_target_triple().to_string();
    let target_triple = parsed.target_triple.clone().unwrap_or_else(|| host_triple.clone());
    let base_action_input = crunch_rust_cache_core::RustUnitActionInput {
        unit_id: format!("cargo-synth-{crate_name}"),
        package_id: format!("cargo-synth-{crate_name}"),
        crate_name,
        target_kind,
        execution_kind: "target".to_string(),
        host_triple,
        target_triple,
        profile: "cargo".to_string(),
        mode: "build".to_string(),
        features: Vec::new(),
        source_digest_blake3: source_digest,
        compiler_digest_blake3: compiler_digest.clone(),
        compiler_version_digest_blake3: compiler_digest.clone(),
        toolchain_closure_digest_blake3: compiler_digest.clone(),
        execution_platform_digest_blake3: compiler_digest,
        semantic_arguments: Vec::new(),
        admitted_environment: request.input.admitted_environment.clone(),
        dependency_artifacts,
        host_artifacts: Vec::new(),
        build_script_facts: Vec::new(),
        native_link_facts: Vec::new(),
        compiler_policy_digest_blake3: context.policy.sandbox_program_blake3.clone(),
    };
    let Ok(action) =
        canonical_wrapper_action(base_action_input.clone(), &arguments_blake3, &declared_inputs, &expected_outputs)
    else {
        return fail(WrapperBypassClass::ManifestInvalid);
    };

    // Build target-directory-independent `cache_action` so identical builds into
    // distinct `CARGO_TARGET_DIR` paths share the exact same `action_ref`.
    let inferred_target_root = resolved_out_dir
        .as_deref()
        .and_then(Path::to_str)
        .and_then(infer_cargo_target_root)
        .unwrap_or_default();
    let canonical_args = canonicalize_cargo_arguments_for_cache_key(
        &request.input.arguments,
        &request.input.working_directory,
        &inferred_target_root,
        resolved_linker.as_deref(),
    );
    let Ok(canonical_arguments_blake3) = arguments_identity_blake3(&canonical_args) else {
        return fail(WrapperBypassClass::ManifestInvalid);
    };
    let canonical_inputs = canonicalize_cargo_inputs_for_cache_key(&declared_inputs, &inferred_target_root);
    let canonical_outputs = canonicalize_cargo_outputs_for_cache_key(&expected_outputs);
    let canonical_env =
        canonicalize_cargo_environment_for_cache_key(&request.input.admitted_environment, &inferred_target_root);
    let direct_and_transitive_deps: Vec<(String, String)> = direct_and_transitive_set.into_iter().collect();
    let mut cache_action_input = base_action_input;
    cache_action_input.admitted_environment = canonical_env;
    for (dep_idx, (dep_name, dep_digest)) in direct_and_transitive_deps.iter().enumerate() {
        cache_action_input.build_script_facts.push(crunch_rust_cache_core::RustBuildFact {
            name: format!("mantle.wrapper.transitive-dep.{dep_idx}.{dep_name}"),
            value_digest_blake3: dep_digest.clone(),
        });
    }
    let Ok(cache_action) = canonical_wrapper_action(
        cache_action_input,
        &canonical_arguments_blake3,
        &canonical_inputs,
        &canonical_outputs,
    ) else {
        return fail(WrapperBypassClass::ManifestInvalid);
    };

    let Ok(manifest) = seal_wrapper_manifest(WrapperInvocationManifestInput {
        policy_id: context.policy.policy_id.clone(),
        action,
        real_compiler_path: request.input.real_compiler_path.clone(),
        arguments_blake3,
        environment_blake3,
        working_directory: request.input.working_directory.clone(),
        readable_roots: context.policy.readable_roots.clone(),
        writable_roots: context.policy.writable_roots.clone(),
        declared_inputs,
        output_contracts: expected_outputs,
        effects: context.policy.effects.clone(),
        limits: context.policy.limits.clone(),
    }) else {
        return fail(WrapperBypassClass::ManifestInvalid);
    };
    let stage_root = stage_root_for_request(request, &manifest.input.output_contracts)?;
    assert!(!path_entry_exists(&stage_root));
    Ok(Ok(AdmittedManifest {
        manifest,
        cache_action,
        stage_root,
        resolved_linker,
        bwrap_extra_ro_binds,
        direct_and_transitive_deps,
    }))
}

fn resolve_host_input_path(working_directory: &str, raw: &str) -> Result<PathBuf, Error> {
    let normalized =
        resolve_normalized_path(working_directory, raw).map_err(|error| Error::Policy(String::from(error.code())))?;
    Ok(PathBuf::from(normalized))
}

struct SynthesizedTreeScanOptions<'a> {
    excluded_file: Option<&'a Path>,
    excluded_dir: Option<&'a Path>,
    rust_only: bool,
    max_depth: usize,
    max_scan_entries: usize,
    max_files: usize,
}

#[cfg(test)]
fn collect_sibling_rust_sources(
    source_file: &Path,
    readable_roots: &[String],
    excluded_dir: Option<&Path>,
    max_depth: usize,
    max_scan_entries: usize,
    max_sibling_files: usize,
) -> Result<Vec<PathBuf>, Error> {
    let Some(source_dir) = source_file.parent() else {
        return Ok(Vec::new());
    };
    collect_synthesized_tree_files(source_dir, readable_roots, SynthesizedTreeScanOptions {
        excluded_file: Some(source_file),
        excluded_dir,
        rust_only: true,
        max_depth,
        max_scan_entries,
        max_files: max_sibling_files,
    })
}

fn collect_synthesized_tree_files(
    root_dir: &Path,
    readable_roots: &[String],
    options: SynthesizedTreeScanOptions<'_>,
) -> Result<Vec<PathBuf>, Error> {
    let SynthesizedTreeScanOptions {
        excluded_file,
        excluded_dir,
        rust_only,
        max_depth,
        max_scan_entries,
        max_files,
    } = options;
    assert!(!root_dir.as_os_str().is_empty());
    let Some(root_dir_text) = root_dir.to_str() else {
        return Err(Error::Policy("rustc-wrapper-source-dir-not-utf8".to_string()));
    };
    if !path_is_within_roots(root_dir_text, readable_roots) {
        return Ok(Vec::new());
    }
    let dir_meta = fs::symlink_metadata(root_dir).map_err(|source| Error::Io {
        context: "stat-synthesized-source-dir".to_string(),
        source,
    })?;
    if !dir_meta.file_type().is_dir() {
        return Ok(Vec::new());
    }
    let canonical_root_dir = fs::canonicalize(root_dir).map_err(|source| Error::Io {
        context: "canonicalize-synthesized-source-dir".to_string(),
        source,
    })?;

    let mut files = BTreeSet::new();
    let mut scanned_entries = 0usize;
    let mut pending = VecDeque::new();
    pending.push_back((root_dir.to_path_buf(), 0usize));

    while let Some((current_dir, depth)) = pending.pop_front() {
        let remaining_scan = max_scan_entries
            .checked_sub(scanned_entries)
            .ok_or_else(|| Error::Bound("rustc-wrapper-sibling-source-scan-limit-exceeded".to_string()))?;
        if remaining_scan == 0 {
            return Err(Error::Bound("rustc-wrapper-sibling-source-scan-limit-exceeded".to_string()));
        }
        let entries = read_directory_entries(&current_dir, remaining_scan)?;
        scanned_entries = scanned_entries
            .checked_add(entries.len())
            .ok_or_else(|| Error::Bound("rustc-wrapper-sibling-source-scan-overflow".to_string()))?;
        for entry in entries {
            let entry_path = entry.path();
            if excluded_file.is_some_and(|excl| entry_path == excl) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&entry_path) else {
                continue;
            };
            // Never follow symlinks: prevents escaping the crate source root via
            // symlinked files or directories.
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.file_type().is_dir() {
                let dir_name = entry_path.file_name().and_then(OsStr::to_str);
                let is_ignored_dir =
                    matches!(dir_name, Some(".git" | ".jj")) || (depth == 0 && dir_name == Some("target"));
                let is_excluded_subtree = excluded_dir.is_some_and(|excluded| excluded.starts_with(&entry_path));
                if is_ignored_dir || is_excluded_subtree {
                    continue;
                }
                let next_depth = depth
                    .checked_add(1)
                    .ok_or_else(|| Error::Bound("rustc-wrapper-sibling-source-depth-overflow".to_string()))?;
                if next_depth > max_depth {
                    return Err(Error::Bound("rustc-wrapper-sibling-source-depth-exceeded".to_string()));
                }
                pending.push_back((entry_path, next_depth));
                continue;
            }
            if !meta.file_type().is_file() {
                continue;
            }
            if rust_only && entry_path.extension().and_then(OsStr::to_str) != Some("rs") {
                continue;
            }
            let Some(entry_text) = entry_path.to_str() else {
                return Err(Error::Policy("rustc-wrapper-sibling-source-not-utf8".to_string()));
            };
            if !path_is_within_roots(entry_text, readable_roots) {
                return Err(Error::Policy("rustc-wrapper-sibling-source-out-of-root".to_string()));
            }
            let canonical_entry = fs::canonicalize(&entry_path).map_err(|source| Error::Io {
                context: "canonicalize-synthesized-sibling-source".to_string(),
                source,
            })?;
            if !canonical_entry.starts_with(&canonical_root_dir) {
                return Err(Error::Policy("rustc-wrapper-sibling-source-escape".to_string()));
            }
            if files.len() >= max_files {
                return Err(Error::Bound("rustc-wrapper-sibling-source-limit-exceeded".to_string()));
            }
            files.insert(entry_path);
        }
    }

    let result: Vec<PathBuf> = files.into_iter().collect();
    assert!(result.len() <= max_files);
    assert!(result.windows(2).all(|pair| pair[0] < pair[1]));
    Ok(result)
}

fn execute_admitted_request(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
) -> Result<WrapperResponse, Error> {
    let manifest = &admitted.manifest;
    let stage_root = admitted.stage_root.as_path();
    assert!(!request.request_ref.is_empty());
    assert!(!manifest.manifest_ref.is_empty());
    if let Some(response) = try_local_cache(context, request, admitted)? {
        return Ok(response);
    }
    if let Some(response) = try_abi_cutoff_local_cache(context, request, admitted)? {
        return Ok(response);
    }
    if let Some(response) = try_shared_cache(context, request, admitted)? {
        return Ok(response);
    }
    compile_and_publish(context, request, admitted, stage_root)
}

#[cfg(test)]
fn abi_cutoff_context_for_request<'a>(
    context: &'a DaemonContext,
    request: &'a WrapperRequest,
    manifest: &'a WrapperInvocationManifest,
) -> early_cutoff::AbiCutoffActionContext<'a> {
    abi_cutoff_context_for_action(context, request, manifest, &manifest.input.action)
}

fn abi_cutoff_context_for_action<'a>(
    context: &'a DaemonContext,
    request: &'a WrapperRequest,
    manifest: &'a WrapperInvocationManifest,
    action: &'a crunch_rust_cache_core::RustUnitAction,
) -> early_cutoff::AbiCutoffActionContext<'a> {
    early_cutoff::AbiCutoffActionContext {
        policy_id: &manifest.input.policy_id,
        real_compiler_path: &manifest.input.real_compiler_path,
        working_directory: Path::new(&request.input.working_directory),
        arguments: &request.input.arguments,
        admitted_environment: &request.input.admitted_environment,
        declared_inputs: &manifest.input.declared_inputs,
        output_contracts: &manifest.input.output_contracts,
        effects: &manifest.input.effects,
        limits: &manifest.input.limits,
        action,
        max_artifact_bytes: context.local_policy.max_tree_bytes,
    }
}

fn try_abi_cutoff_local_cache(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
) -> Result<Option<WrapperResponse>, Error> {
    let manifest = &admitted.manifest;
    let stage_root = admitted.stage_root.as_path();
    if !context.local_policy.reads_enabled {
        return Ok(None);
    }
    let abi_ctx = abi_cutoff_context_for_action(context, request, manifest, &admitted.cache_action);
    let Some(hit) = early_cutoff::lookup_verified_abi_cutoff_hit(&context.cache, context.cache.state_dir(), &abi_ctx)
    else {
        return Ok(None);
    };
    let outcome = match context.cache.restore_blocking(&hit.published_action, stage_root, &context.local_policy) {
        Ok(outcome) => outcome,
        Err(error) => {
            remove_tree_if_exists(stage_root)?;
            if let Some(reason) = casita_payload_integrity_code(&error) {
                let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                    class: WrapperBypassClass::ProtocolFailure,
                    observed_compiler_status: 0,
                    compiler_executed: false,
                    reason,
                })?;
                return Ok(Some(response));
            }
            return Ok(None);
        }
    };
    if outcome.disposition != crunch_rust_cache::CACHE_DISPOSITION_HIT || outcome.selected_result_ref.is_none() {
        remove_tree_if_exists(stage_root)?;
        return Ok(None);
    }
    let verified = match verify_staged_outputs(stage_root, &manifest.input.output_contracts, &manifest.input.limits) {
        Ok(verified) => verified,
        Err(_error) => {
            remove_tree_if_exists(stage_root)?;
            return Ok(None);
        }
    };
    let staged_output_paths = manifest
        .input
        .output_contracts
        .iter()
        .map(|contract| stage_root.join(&contract.staged_relative_path))
        .collect::<Vec<_>>();
    if early_cutoff::record_abi_cutoff_reuse_hit(
        &context.cache,
        &early_cutoff::RecordAbiCutoffHitInput {
            action_ref: &admitted.cache_action.action_ref,
            rustc_version_digest_hex: &admitted.cache_action.input.compiler_version_digest_blake3,
            stage_root,
            staged_output_paths: &staged_output_paths,
            sidecar_root: &context.receipt_dir,
            max_artifact_bytes: context.local_policy.max_tree_bytes,
            write_frontier: context.local_policy.writes_enabled,
        },
        &hit,
    )
    .is_err()
    {
        remove_tree_if_exists(stage_root)?;
        return Ok(None);
    }
    if commit_staged_outputs_with_policy(
        stage_root,
        &manifest.input.output_contracts,
        should_replace_existing_outputs(&context.policy, request),
    )
    .is_err()
    {
        let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
            class: WrapperBypassClass::ProtocolFailure,
            observed_compiler_status: 0,
            compiler_executed: false,
            reason: "cache-output-publication-failed",
        })?;
        return Ok(Some(response));
    }
    record_unit_transitive_deps(context, &verified.digests, &admitted.direct_and_transitive_deps);
    let response =
        completed_response(context, request, manifest, &admitted.cache_action.action_ref, CompletionInput {
            disposition: WrapperDisposition::LocalHit,
            result_ref: outcome.selected_result_ref,
            compiler_status: 0,
            compiler_executed: false,
            stdout: Vec::new(),
            stderr: Vec::new(),
            verified,
            reason: early_cutoff::LOCAL_CACHE_ABI_EARLY_CUTOFF_HIT_REASON,
        })?;
    assert!(context.local_policy.reads_enabled);
    assert_eq!(response.request_ref, request.request_ref);
    Ok(Some(response))
}

fn try_local_cache(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
) -> Result<Option<WrapperResponse>, Error> {
    let manifest = &admitted.manifest;
    let stage_root = admitted.stage_root.as_path();
    if !context.local_policy.reads_enabled {
        return Ok(None);
    }
    let outcome = match context.cache.restore_blocking(&admitted.cache_action, stage_root, &context.local_policy) {
        Ok(outcome) => outcome,
        Err(error) => {
            let reason = casita_payload_integrity_code(&error).unwrap_or("local-cache-restore-failed");
            let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                class: WrapperBypassClass::ProtocolFailure,
                observed_compiler_status: 0,
                compiler_executed: false,
                reason,
            })?;
            return Ok(Some(response));
        }
    };
    if outcome.disposition != crunch_rust_cache::CACHE_DISPOSITION_HIT {
        return Ok(None);
    }
    let response = finish_cache_hit(context, request, admitted, CacheHitInput {
        disposition: WrapperDisposition::LocalHit,
        result_ref: outcome.selected_result_ref,
        reason: "local-cache-hit",
    })?;
    assert!(context.local_policy.reads_enabled);
    assert_eq!(response.request_ref, request.request_ref);
    Ok(Some(response))
}

fn try_shared_cache(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
) -> Result<Option<WrapperResponse>, Error> {
    let manifest = &admitted.manifest;
    let stage_root = admitted.stage_root.as_path();
    if !context.shared_policy.reads_enabled {
        return Ok(None);
    }
    if let Some(quorum_policy) = &context.quorum_policy {
        match quorum_cli::check_quorum_promotion_gate(&context.cache, &admitted.cache_action.action_ref, quorum_policy)
        {
            Ok(decision) if decision.promoted => {}
            Ok(_) => return Ok(None),
            Err(_error) => {
                let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                    class: WrapperBypassClass::ProtocolFailure,
                    observed_compiler_status: 0,
                    compiler_executed: false,
                    reason: "shared-cache-quorum-gate-failed",
                })?;
                return Ok(Some(response));
            }
        }
    }
    let trust_policy = context
        .policy
        .shared_trust_policy
        .as_ref()
        .ok_or_else(|| Error::Policy("rustc-wrapper-shared-trust-policy-missing".to_string()))?;
    let outcome = context.cache.restore_shared_blocking(SharedRestoreRequest {
        action: &admitted.cache_action,
        output_dir: stage_root,
        local_policy: &context.local_policy,
        shared_policy: &context.shared_policy,
        trust_policy,
        sources: &context.sources,
    });
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(_error) => {
            let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                class: WrapperBypassClass::ProtocolFailure,
                observed_compiler_status: 0,
                compiler_executed: false,
                reason: "shared-cache-restore-failed",
            })?;
            return Ok(Some(response));
        }
    };
    if outcome.disposition != SHARED_CACHE_HIT {
        return Ok(None);
    }
    let response = finish_cache_hit(context, request, admitted, CacheHitInput {
        disposition: WrapperDisposition::SharedHit,
        result_ref: outcome.selected_result_ref,
        reason: "shared-cache-hit",
    })?;
    assert!(context.shared_policy.reads_enabled);
    assert_eq!(response.request_ref, request.request_ref);
    Ok(Some(response))
}

struct CacheHitInput<'a> {
    disposition: WrapperDisposition,
    result_ref: Option<String>,
    reason: &'a str,
}

fn finish_cache_hit(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
    input: CacheHitInput<'_>,
) -> Result<WrapperResponse, Error> {
    let manifest = &admitted.manifest;
    let stage_root = admitted.stage_root.as_path();
    assert!(matches!(input.disposition, WrapperDisposition::LocalHit | WrapperDisposition::SharedHit));
    assert!(input.result_ref.is_some());
    let verified = match verify_staged_outputs(stage_root, &manifest.input.output_contracts, &manifest.input.limits) {
        Ok(verified) => verified,
        Err(_error) => {
            return runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                class: WrapperBypassClass::OutputContractUnsupported,
                observed_compiler_status: 0,
                compiler_executed: false,
                reason: "cache-output-validation-failed",
            });
        }
    };
    if commit_staged_outputs_with_policy(
        stage_root,
        &manifest.input.output_contracts,
        should_replace_existing_outputs(&context.policy, request),
    )
    .is_err()
    {
        return runtime_failure_response(context, request, manifest, RuntimeFailureInput {
            class: WrapperBypassClass::ProtocolFailure,
            observed_compiler_status: 0,
            compiler_executed: false,
            reason: "cache-output-publication-failed",
        });
    }
    record_unit_transitive_deps(context, &verified.digests, &admitted.direct_and_transitive_deps);
    completed_response(context, request, manifest, &admitted.cache_action.action_ref, CompletionInput {
        disposition: input.disposition,
        result_ref: input.result_ref,
        compiler_status: 0,
        compiler_executed: false,
        stdout: Vec::new(),
        stderr: Vec::new(),
        verified,
        reason: input.reason,
    })
}

struct CompletionInput<'a> {
    disposition: WrapperDisposition,
    result_ref: Option<String>,
    compiler_status: i32,
    compiler_executed: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    verified: VerifiedArtifacts,
    reason: &'a str,
}

enum ShellStep<T> {
    Continue(T),
    Respond(WrapperResponse),
}

struct LocalPublication {
    result_ref: Option<String>,
    result: Option<crunch_rust_cache_core::RustUnitResult>,
    verified: Option<VerifiedArtifacts>,
}

struct VerifiedCompileInput {
    output: CompilerOutput,
    verified: VerifiedArtifacts,
    preliminary: WrapperReceipt,
}

struct LocalCompileInput<'a> {
    stage_root: &'a Path,
    output: &'a CompilerOutput,
    preliminary: &'a WrapperReceipt,
}

fn compile_and_publish(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
    stage_root: &Path,
) -> Result<WrapperResponse, Error> {
    let manifest = &admitted.manifest;
    assert!(!stage_root.as_os_str().is_empty());
    assert!(!manifest.input.output_contracts.is_empty());
    let output = match start_compiler(context, request, admitted, stage_root)? {
        ShellStep::Continue(output) => output,
        ShellStep::Respond(response) => return Ok(response),
    };
    if output.status != 0 {
        return failed_compile_response(context, request, manifest, output);
    }
    finish_successful_compile(context, request, admitted, stage_root, output)
}

fn start_compiler(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
    stage_root: &Path,
) -> Result<ShellStep<CompilerOutput>, Error> {
    let manifest = &admitted.manifest;
    create_private_directory(stage_root)?;
    let is_bwrap =
        Path::new(&context.policy.sandbox_program).file_name().and_then(|name| name.to_str()) == Some(BWRAP_BASENAME);
    let compiler_stage_root = if is_bwrap {
        Path::new(CANONICAL_SANDBOX_STAGE_ROOT)
    } else {
        stage_root
    };
    let arguments = rewrite_output_arguments(
        &request.input.arguments,
        &manifest.input.output_contracts,
        &request.input.working_directory,
        compiler_stage_root,
    );
    let arguments = match arguments {
        Ok(arguments) => arguments,
        Err(_error) => {
            let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                class: WrapperBypassClass::OutputContractUnsupported,
                observed_compiler_status: 0,
                compiler_executed: false,
                reason: "output-arguments-unsupported",
            })?;
            return Ok(ShellStep::Respond(response));
        }
    };
    let arguments = if let Some(linker) = &admitted.resolved_linker {
        rewrite_linker_arguments(&arguments, linker)
    } else {
        arguments
    };
    let arguments = if context.policy.canonical_remap_enabled {
        match apply_canonical_remap_args(
            &request.input.real_compiler_path,
            &request.input.working_directory,
            compiler_stage_root,
            &manifest.input.declared_inputs,
            &arguments,
        ) {
            Ok(arguments) => arguments,
            Err(_error) => {
                let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                    class: WrapperBypassClass::PolicyRejected,
                    observed_compiler_status: 0,
                    compiler_executed: false,
                    reason: "canonical-remap-planning-failed",
                })?;
                return Ok(ShellStep::Respond(response));
            }
        }
    } else {
        arguments
    };
    let output = match execute_compiler_with_extra_binds(
        context,
        request,
        &manifest.input.declared_inputs,
        &admitted.bwrap_extra_ro_binds,
        stage_root,
        &arguments,
    ) {
        Ok(output) => output,
        Err(_error) => {
            let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                class: WrapperBypassClass::EnforcementUnavailable,
                observed_compiler_status: 0,
                compiler_executed: false,
                reason: "compiler-execution-unavailable",
            })?;
            return Ok(ShellStep::Respond(response));
        }
    };
    assert!(!arguments.is_empty());
    assert!(stage_root.is_dir());
    Ok(ShellStep::Continue(output))
}

fn finish_successful_compile(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
    stage_root: &Path,
    output: CompilerOutput,
) -> Result<WrapperResponse, Error> {
    let manifest = &admitted.manifest;
    assert_eq!(output.status, 0);
    assert!(stage_root.is_dir());
    match declared_inputs_unchanged(manifest) {
        Ok(true) => {}
        Ok(false) => return changed_input_after_execution_response(context, request, manifest, output),
        Err(_error) => {
            return runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                class: WrapperBypassClass::InputChanged,
                observed_compiler_status: output.status,
                compiler_executed: true,
                reason: "input-revalidation-failed",
            });
        }
    }
    if canonicalize_staged_dep_info_outputs(stage_root, &manifest.input.output_contracts).is_err() {
        return runtime_failure_response(context, request, manifest, RuntimeFailureInput {
            class: WrapperBypassClass::OutputContractUnsupported,
            observed_compiler_status: output.status,
            compiler_executed: true,
            reason: "output-validation-failed",
        });
    }
    let verified = match verify_staged_outputs(stage_root, &manifest.input.output_contracts, &manifest.input.limits) {
        Ok(verified) => verified,
        Err(_error) => {
            return runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                class: WrapperBypassClass::OutputContractUnsupported,
                observed_compiler_status: output.status,
                compiler_executed: true,
                reason: "output-validation-failed",
            });
        }
    };
    let preliminary = persist_preliminary_receipt(context, request, admitted, &output, &verified)?;
    publish_verified_compile(context, request, admitted, stage_root, VerifiedCompileInput {
        output,
        verified,
        preliminary,
    })
}

fn canonicalize_staged_dep_info_outputs(stage_root: &Path, contracts: &[WrapperOutputContract]) -> Result<(), Error> {
    let stage_text =
        stage_root.to_str().ok_or_else(|| Error::Policy("rustc-wrapper-stage-path-not-utf8".to_string()))?;
    for contract in contracts {
        if !contract.staged_relative_path.ends_with(".d") {
            continue;
        }
        let staged_path = stage_root.join(&contract.staged_relative_path);
        let metadata = match fs::symlink_metadata(&staged_path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            return Err(Error::Policy("rustc-wrapper-staged-output-kind-invalid".to_string()));
        }
        let bytes = read_file_bounded(&staged_path, contract.max_bytes, "canonicalize-dep-info-staged")?;
        let canonical = canonicalize_dep_info_bytes(&bytes, stage_text);
        if canonical != bytes {
            let canonical_len = u64::try_from(canonical.len())
                .map_err(|_| Error::Bound("rustc-wrapper-staged-output-too-large".to_string()))?;
            if canonical_len > contract.max_bytes {
                return Err(Error::Bound("rustc-wrapper-staged-output-too-large".to_string()));
            }
            replace_staged_file_atomic(&staged_path, &canonical, metadata.permissions())?;
        }
    }
    Ok(())
}

fn persist_preliminary_receipt(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
    output: &CompilerOutput,
    verified: &VerifiedArtifacts,
) -> Result<WrapperReceipt, Error> {
    let manifest = &admitted.manifest;
    let receipt = seal_wrapper_receipt(WrapperReceiptInput {
        request_ref: request.request_ref.clone(),
        manifest_ref: Some(manifest.manifest_ref.clone()),
        policy_id: context.policy.policy_id.clone(),
        disposition: WrapperDisposition::Compiled,
        bypass_class: None,
        action_ref: Some(admitted.cache_action.action_ref.clone()),
        result_ref: None,
        artifact_digests_blake3: verified.digests.clone(),
        compiler_status: output.status,
        compiler_executed: true,
        artifact_commit_complete: false,
        reason_codes: vec!["compiler-finished".to_string()],
    })
    .map_err(|error| Error::Core(String::from(error.code())))?;
    assert_eq!(output.status, 0);
    assert!(!verified.digests.is_empty());
    persist_receipt(&context.receipt_dir, receipt)
}

fn publish_verified_compile(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
    stage_root: &Path,
    input: VerifiedCompileInput,
) -> Result<WrapperResponse, Error> {
    let manifest = &admitted.manifest;
    let publication = match publish_local_compile(context, request, admitted, LocalCompileInput {
        stage_root,
        output: &input.output,
        preliminary: &input.preliminary,
    })? {
        ShellStep::Continue(publication) => publication,
        ShellStep::Respond(response) => return Ok(response),
    };
    if commit_staged_outputs_with_policy(
        stage_root,
        &manifest.input.output_contracts,
        should_replace_existing_outputs(&context.policy, request),
    )
    .is_err()
    {
        return runtime_failure_response(context, request, manifest, RuntimeFailureInput {
            class: WrapperBypassClass::ProtocolFailure,
            observed_compiler_status: input.output.status,
            compiler_executed: true,
            reason: "output-publication-failed",
        });
    }
    let completion_reason = if context.shared_policy.publishes_enabled && !context.async_shared_publication {
        let result = publication
            .result
            .as_ref()
            .ok_or_else(|| Error::Policy("rustc-wrapper-shared-publication-needs-local-result".to_string()))?;
        if publish_shared_result(context, result).is_err() {
            "compiled-shared-publish-degraded"
        } else {
            "compiled"
        }
    } else if context.shared_policy.publishes_enabled && context.async_shared_publication {
        let result = publication
            .result
            .as_ref()
            .ok_or_else(|| Error::Policy("rustc-wrapper-shared-publication-needs-local-result".to_string()))?;
        if let Err(error) = enqueue_async_shared_result(context, result) {
            eprintln!("mantle-rust-cache-daemon:async-shared-enqueue-failed:{error}");
        }
        "compiled"
    } else {
        "compiled"
    };
    let verified = publication.verified.unwrap_or(input.verified);
    record_unit_transitive_deps(context, &verified.digests, &admitted.direct_and_transitive_deps);
    assert_eq!(input.output.status, 0);
    assert!(!verified.digests.is_empty());
    completed_response(context, request, manifest, &admitted.cache_action.action_ref, CompletionInput {
        disposition: WrapperDisposition::Compiled,
        result_ref: publication.result_ref,
        compiler_status: input.output.status,
        compiler_executed: true,
        stdout: input.output.stdout,
        stderr: input.output.stderr,
        verified,
        reason: completion_reason,
    })
}

fn publish_local_compile(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
    input: LocalCompileInput<'_>,
) -> Result<ShellStep<LocalPublication>, Error> {
    let manifest = &admitted.manifest;
    let updated_verified = match canonicalize_staged_archive_outputs_if_enabled(
        context,
        request,
        manifest,
        input.stage_root,
        input.output,
    )? {
        ShellStep::Continue(verified) => verified,
        ShellStep::Respond(rejection) => return Ok(ShellStep::Respond(rejection)),
    };
    if let Some(rejection) =
        enforce_post_compile_entropy_gate(context, request, manifest, input.stage_root, input.output)?
    {
        return Ok(ShellStep::Respond(rejection));
    }
    if !context.local_policy.writes_enabled {
        return Ok(ShellStep::Continue(LocalPublication {
            result_ref: None,
            result: None,
            verified: updated_verified,
        }));
    }
    let result = context.cache.publish_blocking(PublishRequest {
        action: &admitted.cache_action,
        output_dir: input.stage_root,
        producer_receipt_ref: &input.preliminary.receipt_ref,
        policy: &context.local_policy,
    });
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            eprintln!("mantle-rust-cache-daemon:local-cache-publication-failed:{error}");
            let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                class: WrapperBypassClass::ProtocolFailure,
                observed_compiler_status: input.output.status,
                compiler_executed: true,
                reason: "local-cache-publication-failed",
            })?;
            return Ok(ShellStep::Respond(response));
        }
    };
    if let Err(_error) = record_publish_early_cutoff(context, request, admitted, input.stage_root) {
        let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
            class: WrapperBypassClass::ProtocolFailure,
            observed_compiler_status: input.output.status,
            compiler_executed: true,
            reason: "early-cutoff-recording-failed",
        })?;
        return Ok(ShellStep::Respond(response));
    }
    assert!(!result.result_ref.is_empty());
    assert_eq!(result.input.action_ref, admitted.cache_action.action_ref);
    Ok(ShellStep::Continue(LocalPublication {
        result_ref: Some(result.result_ref.clone()),
        result: Some(result),
        verified: updated_verified,
    }))
}

fn record_publish_early_cutoff(
    context: &DaemonContext,
    request: &WrapperRequest,
    admitted: &AdmittedManifest,
    stage_root: &Path,
) -> Result<early_cutoff::PublishEarlyCutoffReport, Error> {
    let manifest = &admitted.manifest;
    let staged_output_paths = manifest
        .input
        .output_contracts
        .iter()
        .map(|contract| stage_root.join(&contract.staged_relative_path))
        .collect::<Vec<_>>();
    let report =
        early_cutoff::record_published_compile_early_cutoff(&context.cache, &early_cutoff::PublishEarlyCutoffInput {
            action_ref: &admitted.cache_action.action_ref,
            rustc_version_digest_hex: &admitted.cache_action.input.compiler_version_digest_blake3,
            fallback_crate_name: &admitted.cache_action.input.crate_name,
            fallback_target_triple: &admitted.cache_action.input.target_triple,
            working_directory: Path::new(&request.input.working_directory),
            arguments: &request.input.arguments,
            stage_root,
            staged_output_paths: &staged_output_paths,
            sidecar_root: &context.receipt_dir,
            max_artifact_bytes: context.local_policy.max_tree_bytes,
        })?;
    let abi_ctx = abi_cutoff_context_for_action(context, request, manifest, &admitted.cache_action);
    let _index_path = early_cutoff::record_abi_cutoff_index_for_published_compile(context.cache.state_dir(), &abi_ctx)?;
    Ok(report)
}

fn completed_response(
    context: &DaemonContext,
    request: &WrapperRequest,
    manifest: &WrapperInvocationManifest,
    action_ref: &str,
    input: CompletionInput<'_>,
) -> Result<WrapperResponse, Error> {
    assert!(!input.reason.is_empty());
    assert!(!manifest.manifest_ref.is_empty());
    let receipt = seal_wrapper_receipt(WrapperReceiptInput {
        request_ref: request.request_ref.clone(),
        manifest_ref: Some(manifest.manifest_ref.clone()),
        policy_id: context.policy.policy_id.clone(),
        disposition: input.disposition,
        bypass_class: None,
        action_ref: Some(action_ref.to_string()),
        result_ref: input.result_ref,
        artifact_digests_blake3: input.verified.digests,
        compiler_status: input.compiler_status,
        compiler_executed: input.compiler_executed,
        artifact_commit_complete: true,
        reason_codes: vec![input.reason.to_string()],
    })
    .map_err(|error| Error::Core(String::from(error.code())))?;
    let receipt = persist_receipt(&context.receipt_dir, receipt)?;
    response_from_facts(request, ResponseFacts {
        disposition: input.disposition,
        bypass_class: None,
        reason_codes: vec![input.reason.to_string()],
        compiler_status: input.compiler_status,
        stdout: input.stdout,
        stderr: input.stderr,
        artifact_commit_complete: true,
        receipt_ref: Some(receipt.receipt_ref),
    })
}

fn declared_inputs_unchanged(manifest: &WrapperInvocationManifest) -> Result<bool, Error> {
    for input in &manifest.input.declared_inputs {
        if !verify_declared_input(input, manifest.input.limits.artifact_bytes)? {
            return Ok(false);
        }
    }
    assert!(!manifest.input.declared_inputs.is_empty());
    Ok(true)
}

fn changed_input_after_execution_response(
    context: &DaemonContext,
    request: &WrapperRequest,
    manifest: &WrapperInvocationManifest,
    output: CompilerOutput,
) -> Result<WrapperResponse, Error> {
    assert_eq!(output.status, 0);
    assert!(!manifest.manifest_ref.is_empty());
    let decision = crunch_rust_cache_core::wrapper::failure_decision(
        context.policy.failure_mode,
        WrapperBypassClass::InputChanged,
    );
    let (disposition, status) = match decision {
        WrapperDecision::Bypass(_) => (WrapperDisposition::Bypass, 0),
        WrapperDecision::Reject(_) => (WrapperDisposition::Rejected, EXIT_PROTOCOL_FAILURE),
        WrapperDecision::StrongEligible => {
            return Err(Error::Protocol("rustc-wrapper-input-change-decision-invalid".to_string()));
        }
    };
    let receipt = persist_receipt(
        &context.receipt_dir,
        seal_wrapper_receipt(WrapperReceiptInput {
            request_ref: request.request_ref.clone(),
            manifest_ref: Some(manifest.manifest_ref.clone()),
            policy_id: context.policy.policy_id.clone(),
            disposition,
            bypass_class: Some(WrapperBypassClass::InputChanged),
            action_ref: Some(manifest.input.action.action_ref.clone()),
            result_ref: None,
            artifact_digests_blake3: Vec::new(),
            compiler_status: output.status,
            compiler_executed: true,
            artifact_commit_complete: false,
            reason_codes: vec!["input-changed-after-execution".to_string()],
        })
        .map_err(|error| Error::Core(String::from(error.code())))?,
    )?;
    response_from_facts(request, ResponseFacts {
        disposition,
        bypass_class: Some(WrapperBypassClass::InputChanged),
        reason_codes: vec!["input-changed-after-execution".to_string()],
        compiler_status: status,
        stdout: Vec::new(),
        stderr: Vec::new(),
        artifact_commit_complete: false,
        receipt_ref: Some(receipt.receipt_ref),
    })
}

struct RuntimeFailureInput<'a> {
    class: WrapperBypassClass,
    observed_compiler_status: i32,
    compiler_executed: bool,
    reason: &'a str,
}

fn casita_payload_integrity_code(error: &crunch_rust_cache::Error) -> Option<&'static str> {
    match error {
        crunch_rust_cache::Error::Castore(message) if message.contains(CASITA_ENVELOPE_INVALID) => {
            Some(CASITA_ENVELOPE_INVALID)
        }
        crunch_rust_cache::Error::Castore(message) if message.contains(CASITA_ROOT_MISSING) => {
            Some(CASITA_ROOT_MISSING)
        }
        crunch_rust_cache::Error::Authority(crunch_store::Error::Store(message))
            if message.starts_with(CASITA_ENVELOPE_INVALID) =>
        {
            Some(CASITA_ENVELOPE_INVALID)
        }
        crunch_rust_cache::Error::Authority(crunch_store::Error::Store(message))
            if message.starts_with(CASITA_ROOT_MISSING) =>
        {
            Some(CASITA_ROOT_MISSING)
        }
        _ => None,
    }
}

fn is_casita_integrity_reason(reason: &str) -> bool {
    matches!(reason, CASITA_ENVELOPE_INVALID | CASITA_ROOT_MISSING)
}

fn is_fail_closed_gate_reason(reason: &str) -> bool {
    is_casita_integrity_reason(reason)
        || matches!(
            reason,
            ARTIFACT_ENTROPY_LEAK_REASON_CODE
                | ARTIFACT_ENTROPY_GATE_LIMIT_REASON_CODE
                | AR_CANONICALIZATION_FAILED_REASON_CODE
                | ARCHIVE_CANONICALIZATION_FAILED_REASON_CODE
                | ELF_CANONICALIZATION_FAILED_REASON_CODE
        )
}

fn runtime_failure_response(
    context: &DaemonContext,
    request: &WrapperRequest,
    manifest: &WrapperInvocationManifest,
    input: RuntimeFailureInput<'_>,
) -> Result<WrapperResponse, Error> {
    assert!(!input.reason.is_empty());
    assert!(!manifest.manifest_ref.is_empty());
    let decision = if is_fail_closed_gate_reason(input.reason) {
        WrapperDecision::Reject(input.class)
    } else {
        crunch_rust_cache_core::wrapper::failure_decision(context.policy.failure_mode, input.class)
    };
    let (disposition, response_status) = match decision {
        WrapperDecision::Bypass(_) => (WrapperDisposition::Bypass, 0),
        WrapperDecision::Reject(_) => (WrapperDisposition::Rejected, EXIT_PROTOCOL_FAILURE),
        WrapperDecision::StrongEligible => {
            return Err(Error::Protocol("rustc-wrapper-runtime-failure-decision-invalid".to_string()));
        }
    };
    let receipt = persist_receipt(
        &context.receipt_dir,
        seal_wrapper_receipt(WrapperReceiptInput {
            request_ref: request.request_ref.clone(),
            manifest_ref: Some(manifest.manifest_ref.clone()),
            policy_id: context.policy.policy_id.clone(),
            disposition,
            bypass_class: Some(input.class),
            action_ref: Some(manifest.input.action.action_ref.clone()),
            result_ref: None,
            artifact_digests_blake3: Vec::new(),
            compiler_status: input.observed_compiler_status,
            compiler_executed: input.compiler_executed,
            artifact_commit_complete: false,
            reason_codes: vec![input.reason.to_string()],
        })
        .map_err(|error| Error::Core(String::from(error.code())))?,
    )?;
    response_from_facts(request, ResponseFacts {
        disposition,
        bypass_class: Some(input.class),
        reason_codes: vec![input.reason.to_string()],
        compiler_status: response_status,
        stdout: Vec::new(),
        stderr: if is_fail_closed_gate_reason(input.reason) {
            format!("mantle-rustc-wrapper:rejected:{}\n", input.reason).into_bytes()
        } else {
            Vec::new()
        },
        artifact_commit_complete: false,
        receipt_ref: Some(receipt.receipt_ref),
    })
}

fn failed_compile_response(
    context: &DaemonContext,
    request: &WrapperRequest,
    manifest: &WrapperInvocationManifest,
    output: CompilerOutput,
) -> Result<WrapperResponse, Error> {
    assert_ne!(output.status, 0);
    assert!(!manifest.manifest_ref.is_empty());
    let reason = if output.did_timeout {
        "compiler-timeout"
    } else {
        "compiler-failed"
    };
    let receipt = persist_receipt(
        &context.receipt_dir,
        seal_wrapper_receipt(WrapperReceiptInput {
            request_ref: request.request_ref.clone(),
            manifest_ref: Some(manifest.manifest_ref.clone()),
            policy_id: context.policy.policy_id.clone(),
            disposition: WrapperDisposition::Compiled,
            bypass_class: None,
            action_ref: Some(manifest.input.action.action_ref.clone()),
            result_ref: None,
            artifact_digests_blake3: Vec::new(),
            compiler_status: output.status,
            compiler_executed: true,
            artifact_commit_complete: false,
            reason_codes: vec![reason.to_string()],
        })
        .map_err(|error| Error::Core(String::from(error.code())))?,
    )?;
    response_from_facts(request, ResponseFacts {
        disposition: WrapperDisposition::Compiled,
        bypass_class: None,
        reason_codes: vec![reason.to_string()],
        compiler_status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
        artifact_commit_complete: false,
        receipt_ref: Some(receipt.receipt_ref),
    })
}

fn decision_response(
    context: &DaemonContext,
    request: &WrapperRequest,
    manifest: Option<&WrapperInvocationManifest>,
    decision: WrapperDecision,
) -> Result<WrapperResponse, Error> {
    assert_ne!(decision, WrapperDecision::StrongEligible);
    assert!(!context.policy.policy_id.is_empty());
    let (disposition, class, status, reason) = match decision {
        WrapperDecision::StrongEligible => {
            return Err(Error::Protocol("rustc-wrapper-unexecuted-eligible-request".to_string()));
        }
        WrapperDecision::Bypass(class) => (WrapperDisposition::Bypass, class, 0, "bypass"),
        WrapperDecision::Reject(class) => (WrapperDisposition::Rejected, class, EXIT_PROTOCOL_FAILURE, "rejected"),
    };
    let receipt = persist_receipt(
        &context.receipt_dir,
        seal_wrapper_receipt(WrapperReceiptInput {
            request_ref: request.request_ref.clone(),
            manifest_ref: manifest.map(|value| value.manifest_ref.clone()),
            policy_id: context.policy.policy_id.clone(),
            disposition,
            bypass_class: Some(class),
            action_ref: manifest.map(|value| value.input.action.action_ref.clone()),
            result_ref: None,
            artifact_digests_blake3: Vec::new(),
            compiler_status: status,
            compiler_executed: false,
            artifact_commit_complete: false,
            reason_codes: vec![format!("{reason}-{class:?}").to_ascii_lowercase()],
        })
        .map_err(|error| Error::Core(String::from(error.code())))?,
    )?;
    response_from_facts(request, ResponseFacts {
        disposition,
        bypass_class: Some(class),
        reason_codes: vec![format!("{reason}-{class:?}").to_ascii_lowercase()],
        compiler_status: status,
        stdout: Vec::new(),
        stderr: Vec::new(),
        artifact_commit_complete: false,
        receipt_ref: Some(receipt.receipt_ref),
    })
}

fn response_from_facts(request: &WrapperRequest, facts: ResponseFacts) -> Result<WrapperResponse, Error> {
    let response = WrapperResponse {
        schema: WRAPPER_RESPONSE_SCHEMA.to_string(),
        request_ref: request.request_ref.clone(),
        disposition: facts.disposition,
        bypass_class: facts.bypass_class,
        reason_codes: facts.reason_codes,
        compiler_status: facts.compiler_status,
        stdout: facts.stdout,
        stderr: facts.stderr,
        artifact_commit_complete: facts.artifact_commit_complete,
        receipt_ref: facts.receipt_ref,
    };
    validate_wrapper_response(&response, crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES)
        .map_err(|error| Error::Core(String::from(error.code())))?;
    assert_eq!(response.request_ref, request.request_ref);
    Ok(response)
}

#[cfg(test)]
fn execute_compiler(
    context: &DaemonContext,
    request: &WrapperRequest,
    declared_inputs: &[DeclaredInput],
    stage_root: &Path,
    rewritten_arguments: &[String],
) -> Result<CompilerOutput, Error> {
    execute_compiler_with_extra_binds(context, request, declared_inputs, &[], stage_root, rewritten_arguments)
}

fn execute_compiler_with_extra_binds(
    context: &DaemonContext,
    request: &WrapperRequest,
    declared_inputs: &[DeclaredInput],
    extra_ro_binds: &[String],
    stage_root: &Path,
    rewritten_arguments: &[String],
) -> Result<CompilerOutput, Error> {
    let mut stdout_sink = std::io::sink();
    let mut stderr_sink = std::io::sink();
    execute_compiler_with_sinks(
        context,
        request,
        declared_inputs,
        extra_ro_binds,
        stage_root,
        rewritten_arguments,
        &mut stdout_sink,
        &mut stderr_sink,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_compiler_with_sinks(
    context: &DaemonContext,
    request: &WrapperRequest,
    declared_inputs: &[DeclaredInput],
    extra_ro_binds: &[String],
    stage_root: &Path,
    rewritten_arguments: &[String],
    stdout_sink: &mut (dyn Write + Send),
    stderr_sink: &mut (dyn Write + Send),
) -> Result<CompilerOutput, Error> {
    if !enforcement_is_available(&context.policy) {
        return Err(Error::Policy("rustc-wrapper-sandbox-changed-before-execution".to_string()));
    }
    assert!(context.policy.limits.elapsed_millis > 0);
    let stdout_limit_bytes = usize::try_from(context.policy.limits.stdout_bytes)
        .map_err(|_| Error::Bound("compiler-stdout-capacity-unrepresentable".to_string()))?;
    let stderr_limit_bytes = usize::try_from(context.policy.limits.stderr_bytes)
        .map_err(|_| Error::Bound("compiler-stderr-capacity-unrepresentable".to_string()))?;
    let mut command = sandbox_command_with_extra_binds(
        &context.policy,
        request,
        declared_inputs,
        extra_ro_binds,
        stage_root,
        rewritten_arguments,
    )?;
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|source| Error::Io {
        context: "spawn-sandboxed-compiler".to_string(),
        source,
    })?;
    let streamed = procmacro_stream::stream_pipes_with_tee(
        &mut child,
        stdout_sink,
        stderr_sink,
        procmacro_stream::StreamTeeConfig {
            max_stdout_capture_bytes: stdout_limit_bytes,
            max_stderr_capture_bytes: stderr_limit_bytes,
            timeout: Some(Duration::from_millis(context.policy.limits.elapsed_millis)),
            preserve_complete_lines: true,
            post_exit_drain_timeout: procmacro_stream::DEFAULT_POST_EXIT_DRAIN_TIMEOUT,
            poll_interval: Duration::from_millis(CHILD_POLL_MILLIS),
        },
    )
    .map_err(|error| match error {
        procmacro_stream::ProcMacroStreamError::Io { context, source } => Error::Io {
            context: context.to_string(),
            source,
        },
        other => Error::Process(format!("rustc-wrapper-stream:{other}")),
    })?;
    let status = if streamed.did_timeout {
        EXIT_TIMEOUT
    } else {
        exit_code(streamed.status)
    };
    if streamed.did_timeout {
        assert_eq!(status, EXIT_TIMEOUT);
    }
    Ok(CompilerOutput {
        status,
        stdout: streamed.stdout_captured,
        stderr: streamed.stderr_captured,
        did_timeout: streamed.did_timeout,
    })
}

#[cfg(test)]
fn wait_for_compiler(child: &mut std::process::Child, timeout_millis: u64) -> Result<(ExitStatus, bool), Error> {
    let poll_count_max = timeout_millis
        .checked_div(CHILD_POLL_MILLIS)
        .and_then(|count| count.checked_add(2))
        .ok_or_else(|| Error::Bound("rustc-wrapper-compiler-poll-count-overflow".to_string()))?;
    assert!(timeout_millis > 0);
    assert!(poll_count_max > 0);
    for _ in 0..poll_count_max {
        if let Some(status) = child.try_wait().map_err(|source| Error::Io {
            context: "poll-sandboxed-compiler".to_string(),
            source,
        })? {
            return Ok((status, false));
        }
        thread::sleep(Duration::from_millis(CHILD_POLL_MILLIS));
    }
    child.kill().map_err(|source| Error::Io {
        context: "kill-sandboxed-compiler".to_string(),
        source,
    })?;
    let status = child.wait().map_err(|source| Error::Io {
        context: "wait-killed-compiler".to_string(),
        source,
    })?;
    assert!(poll_count_max > 1);
    Ok((status, true))
}

#[cfg(test)]
fn sandbox_command(
    policy: &WrapperDaemonPolicy,
    request: &WrapperRequest,
    declared_inputs: &[DeclaredInput],
    stage_root: &Path,
    rewritten_arguments: &[String],
) -> Result<Command, Error> {
    sandbox_command_with_extra_binds(policy, request, declared_inputs, &[], stage_root, rewritten_arguments)
}

fn sandbox_command_with_extra_binds(
    policy: &WrapperDaemonPolicy,
    request: &WrapperRequest,
    declared_inputs: &[DeclaredInput],
    extra_ro_binds: &[String],
    stage_root: &Path,
    rewritten_arguments: &[String],
) -> Result<Command, Error> {
    assert!(!policy.sandbox_program.is_empty());
    assert!(!declared_inputs.is_empty());
    assert!(stage_root.is_dir());
    assert!(!rewritten_arguments.is_empty());
    let sandbox_path = Path::new(&policy.sandbox_program);
    let is_bwrap = sandbox_path.file_name().and_then(|name| name.to_str()) == Some(BWRAP_BASENAME);
    let mut command = Command::new(&policy.sandbox_program);
    command.env_clear();
    for &(name, default_value) in CANONICAL_SANDBOX_ENV_DEFAULTS {
        if !request.input.admitted_environment.contains_key(name) {
            command.env(name, default_value);
        }
    }
    for (name, value) in &request.input.admitted_environment {
        command.env(name, value);
    }
    if is_bwrap {
        if !request.input.admitted_environment.contains_key("LD_LIBRARY_PATH")
            && let Some(toolchain_root) = compiler_toolchain_root(Path::new(&request.input.real_compiler_path))
        {
            let toolchain_lib = toolchain_root.join("lib");
            if toolchain_lib.join("rustlib").is_dir() {
                command.env("LD_LIBRARY_PATH", &toolchain_lib);
            }
        }
        command.args([
            "--die-with-parent",
            "--unshare-user",
            "--uid",
            CANONICAL_SANDBOX_UID,
            "--gid",
            CANONICAL_SANDBOX_GID,
            "--unshare-uts",
            "--hostname",
            CANONICAL_SANDBOX_HOSTNAME,
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-net",
            "--new-session",
            "--tmpfs",
            "/",
            "--dev",
            "/dev",
            "--dev-bind",
            "/dev/null",
            "/dev/random",
            "--dev-bind",
            "/dev/null",
            "/dev/urandom",
            "--proc",
            "/proc",
            "--dir",
            "/tmp",
        ]);
        command.args(["--dir", &request.input.working_directory]);
        if let Some(out_dir_env) = request.input.admitted_environment.get("OUT_DIR")
            && out_dir_env.starts_with('/')
        {
            command.args(["--dir", out_dir_env]);
        }
        let mut bound_paths = BTreeSet::new();
        let runtime_ro_binds = plan_bwrap_runtime_ro_binds(policy, &request.input.real_compiler_path, Path::exists);
        for bind_path in &runtime_ro_binds {
            if bound_paths.insert(bind_path.as_str()) {
                command.args(["--ro-bind", bind_path, bind_path]);
            }
        }
        let store_backed_toolchain = is_deterministic_store_path(&request.input.real_compiler_path)
            || is_deterministic_store_path(&policy.sandbox_program);
        let bind_nix_store = policy.readable_roots.iter().any(|root| root == "/nix/store")
            && (store_backed_toolchain || declared_inputs.iter().any(|input| input.path == "/nix/store"));
        if bind_nix_store && Path::new("/nix/store").exists() && bound_paths.insert("/nix/store") {
            command.args(["--ro-bind", "/nix/store", "/nix/store"]);
        }
        let bind_mantle_store = policy.readable_roots.iter().any(|root| root == STORE_PREFIX)
            && (store_backed_toolchain || declared_inputs.iter().any(|input| input.path == STORE_PREFIX));
        if bind_mantle_store && Path::new(STORE_PREFIX).exists() && bound_paths.insert(STORE_PREFIX) {
            command.args(["--ro-bind", STORE_PREFIX, STORE_PREFIX]);
        }
        for input in declared_inputs {
            if runtime_ro_binds.iter().any(|bound| path_contains_or_equals(bound, &input.path))
                || (bind_nix_store && input.path.starts_with("/nix/store/"))
                || (bind_mantle_store && input.path.starts_with("/mantle/store/"))
            {
                continue;
            }
            if bound_paths.insert(input.path.as_str()) {
                command.args(["--ro-bind", &input.path, &input.path]);
            }
        }
        for extra_path in extra_ro_binds {
            if runtime_ro_binds.iter().any(|bound| path_contains_or_equals(bound, extra_path)) {
                continue;
            }
            if bound_paths.insert(extra_path.as_str()) {
                command.args(["--ro-bind", extra_path, extra_path]);
            }
        }
        let stage_root_text =
            stage_root.to_str().ok_or_else(|| Error::Policy("rustc-wrapper-stage-path-not-utf8".to_string()))?;
        command.args(["--bind", stage_root_text, CANONICAL_SANDBOX_STAGE_ROOT]);
        if rewritten_arguments.iter().any(|argument| argument.contains(stage_root_text)) {
            command.args(["--bind", stage_root_text, stage_root_text]);
        }
        command.args([
            "--chdir",
            &request.input.working_directory,
            "--",
            &request.input.real_compiler_path,
        ]);
    } else {
        #[cfg(not(test))]
        return Err(Error::Policy("rustc-wrapper-sandbox-provider-unsupported".to_string()));
        #[cfg(test)]
        {
            command.arg("--").arg(&request.input.real_compiler_path);
            command.current_dir(&request.input.working_directory);
        }
    }
    command.args(rewritten_arguments);
    assert!(!rewritten_arguments.is_empty());
    Ok(command)
}

fn compiler_toolchain_root(real_compiler_path: &Path) -> Option<PathBuf> {
    if !real_compiler_path.is_absolute() {
        return None;
    }
    if real_compiler_path.components().any(|component| matches!(component, Component::ParentDir)) {
        return None;
    }
    let compiler_text = real_compiler_path.to_str()?;
    if path_contains_or_equals(NIX_STORE_PREFIX, compiler_text) {
        return None;
    }
    let bin_dir = real_compiler_path.parent()?;
    if bin_dir.file_name() != Some(OsStr::new("bin")) {
        return None;
    }
    let toolchain_root = bin_dir.parent()?;
    let normal_components =
        toolchain_root.components().filter(|component| matches!(component, Component::Normal(_))).count();
    if normal_components < 2 {
        return None;
    }
    Some(toolchain_root.to_path_buf())
}

fn plan_bwrap_runtime_ro_binds(
    policy: &WrapperDaemonPolicy,
    real_compiler_path: &str,
    path_exists: impl Fn(&Path) -> bool,
) -> Vec<String> {
    let mut planned = BTreeSet::new();
    let is_nix_compiler = path_contains_or_equals(NIX_STORE_PREFIX, real_compiler_path);
    let nix_store_readable = policy.readable_roots.iter().any(|root| root == NIX_STORE_PREFIX);
    let has_nix_ld = !is_nix_compiler && path_exists(Path::new(NIX_LD_SHARE_DIR));

    if path_exists(Path::new(NIX_STORE_PREFIX)) && (nix_store_readable || has_nix_ld) {
        planned.insert(NIX_STORE_PREFIX.to_string());
    }

    if !is_nix_compiler {
        for dir in SYSTEM_LOADER_RO_BIND_DIRS {
            if path_exists(Path::new(dir)) {
                planned.insert((*dir).to_string());
            }
        }
        if has_nix_ld {
            planned.insert(NIX_LD_SHARE_DIR.to_string());
        }
        if let Some(toolchain_root) = compiler_toolchain_root(Path::new(real_compiler_path))
            && path_exists(&toolchain_root)
            && let Some(root_text) = toolchain_root.to_str()
        {
            let covered_by_existing = planned.iter().any(|bound| path_contains_or_equals(bound, root_text));
            if !covered_by_existing {
                planned.insert(root_text.to_string());
            }
        }
    }

    let result: Vec<String> = planned.into_iter().collect();
    assert!(result.windows(2).all(|pair| pair[0] < pair[1]));
    result
}

fn rewrite_output_arguments(
    arguments: &[String],
    contracts: &[WrapperOutputContract],
    working_directory: &str,
    stage_root: &Path,
) -> Result<Vec<String>, Error> {
    assert!(!arguments.is_empty());
    assert!(!contracts.is_empty());
    let stage_text =
        stage_root.to_str().ok_or_else(|| Error::Policy("rustc-wrapper-stage-path-not-utf8".to_string()))?;
    let common_parent = common_destination_parent(contracts)?;
    let common_parent_text = common_parent
        .to_str()
        .ok_or_else(|| Error::Policy("rustc-wrapper-output-parent-not-utf8".to_string()))?;
    let common_parent_normalized = resolve_normalized_path(working_directory, common_parent_text)
        .map_err(|error| Error::Policy(String::from(error.code())))?;
    let mut staged_by_destination = BTreeMap::new();
    for contract in contracts {
        let normalized_dest = resolve_normalized_path(working_directory, &contract.destination_path)
            .map_err(|error| Error::Policy(String::from(error.code())))?;
        let staged = stage_root.join(&contract.staged_relative_path);
        let staged_text =
            staged.to_str().ok_or_else(|| Error::Policy("rustc-wrapper-staged-output-not-utf8".to_string()))?;
        staged_by_destination.insert(normalized_dest, staged_text.to_string());
    }

    let mut rewritten = Vec::with_capacity(arguments.len());
    let mut index = 0usize;
    while index < arguments.len() {
        let arg = &arguments[index];
        // Explicitly preserve input/search/sysroot/remap flags and their paired values untouched.
        if matches!(arg.as_str(), "-L" | "--extern" | "--sysroot" | "--remap-path-prefix") {
            rewritten.push(arg.clone());
            if let Some(next) = arguments.get(index + 1) {
                rewritten.push(next.clone());
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if (arg.starts_with("-L") && arg.len() > 2 && !arg.starts_with("--"))
            || arg.starts_with("--extern=")
            || arg.starts_with("--sysroot=")
            || arg.starts_with("--remap-path-prefix=")
        {
            rewritten.push(arg.clone());
            index += 1;
            continue;
        }
        // Fail closed on missing or unmatched `--out-dir <DIR>` / `--out-dir=<DIR>`.
        if arg == "--out-dir" {
            let next =
                arguments.get(index + 1).ok_or_else(|| Error::Policy("rustc-wrapper-out-dir-missing".to_string()))?;
            let resolved = resolve_normalized_path(working_directory, next)
                .map_err(|error| Error::Policy(String::from(error.code())))?;
            if resolved != common_parent_normalized {
                return Err(Error::Policy("rustc-wrapper-out-dir-unmatched".to_string()));
            }
            rewritten.push(arg.clone());
            rewritten.push(stage_text.to_string());
            index += 2;
            continue;
        }
        if let Some(out_dir_val) = arg.strip_prefix("--out-dir=") {
            let resolved = resolve_normalized_path(working_directory, out_dir_val)
                .map_err(|error| Error::Policy(String::from(error.code())))?;
            if resolved != common_parent_normalized {
                return Err(Error::Policy("rustc-wrapper-out-dir-unmatched".to_string()));
            }
            rewritten.push(format!("--out-dir={stage_text}"));
            index += 1;
            continue;
        }
        // Fail closed on missing or unmatched `-o <PATH>` / `-o<PATH>`.
        if arg == "-o" {
            let next = arguments
                .get(index + 1)
                .ok_or_else(|| Error::Policy("rustc-wrapper-output-file-missing".to_string()))?;
            let resolved = resolve_normalized_path(working_directory, next)
                .map_err(|error| Error::Policy(String::from(error.code())))?;
            let staged = staged_by_destination
                .get(&resolved)
                .ok_or_else(|| Error::Policy("rustc-wrapper-output-file-unmatched".to_string()))?;
            rewritten.push(arg.clone());
            rewritten.push(staged.clone());
            index += 2;
            continue;
        }
        if let Some(out_val) = arg.strip_prefix("-o")
            && !out_val.is_empty()
            && !arg.starts_with("--")
        {
            let resolved = resolve_normalized_path(working_directory, out_val)
                .map_err(|error| Error::Policy(String::from(error.code())))?;
            let staged = staged_by_destination
                .get(&resolved)
                .ok_or_else(|| Error::Policy("rustc-wrapper-output-file-unmatched".to_string()))?;
            rewritten.push(format!("-o{staged}"));
            index += 1;
            continue;
        }
        // Fail closed on missing `--emit` value or any unmatched `--emit` explicit `kind=PATH`.
        if arg == "--emit" {
            let next =
                arguments.get(index + 1).ok_or_else(|| Error::Policy("rustc-wrapper-emit-missing".to_string()))?;
            let rewritten_spec = rewrite_emit_spec_paths(next, working_directory, &staged_by_destination)?;
            rewritten.push(arg.clone());
            rewritten.push(rewritten_spec);
            index += 2;
            continue;
        }
        if let Some(emit_spec) = arg.strip_prefix("--emit=") {
            let rewritten_spec = rewrite_emit_spec_paths(emit_spec, working_directory, &staged_by_destination)?;
            rewritten.push(format!("--emit={rewritten_spec}"));
            index += 1;
            continue;
        }
        // Preserve non-rustc mock fixtures (e.g. `cp <src> <dst>`) that pass an exact
        // destination file path as a positional argument without rewriting directories.
        if let Some(staged) = staged_by_destination.get(arg.as_str()) {
            rewritten.push(staged.clone());
        } else {
            rewritten.push(arg.clone());
        }
        index += 1;
    }
    if rewritten == arguments {
        return Err(Error::Policy("rustc-wrapper-output-arguments-not-rewritten".to_string()));
    }
    assert_eq!(rewritten.len(), arguments.len());
    Ok(rewritten)
}

fn rewrite_emit_spec_paths(
    spec: &str,
    working_directory: &str,
    staged_by_destination: &BTreeMap<String, String>,
) -> Result<String, Error> {
    if spec.is_empty() {
        return Err(Error::Policy("rustc-wrapper-emit-missing".to_string()));
    }
    let mut parts = Vec::new();
    for item in spec.split(',') {
        match item.split_once('=') {
            Some((kind, raw_path)) => {
                let resolved = resolve_normalized_path(working_directory, raw_path)
                    .map_err(|error| Error::Policy(String::from(error.code())))?;
                let staged = staged_by_destination
                    .get(&resolved)
                    .ok_or_else(|| Error::Policy("rustc-wrapper-emit-path-unmatched".to_string()))?;
                parts.push(format!("{kind}={staged}"));
            }
            None => parts.push(item.to_string()),
        }
    }
    Ok(parts.join(","))
}

/// Append deterministic, deduplicated, longest-prefix-first `--remap-path-prefix`
/// arguments for real `rustc` invocations. Non-`rustc` compilers and mock scripts
/// are preserved untouched.
pub fn apply_canonical_remap_args(
    compiler_path: &str,
    working_directory: &str,
    stage_root: &Path,
    declared_inputs: &[DeclaredInput],
    arguments: &[String],
) -> Result<Vec<String>, Error> {
    let stage_text =
        stage_root.to_str().ok_or_else(|| Error::Policy("rustc-wrapper-stage-path-not-utf8".to_string()))?;
    let host_roots = collect_declared_host_roots(working_directory, stage_text, declared_inputs);
    let host_root_refs = host_roots.iter().map(String::as_str).collect::<Vec<_>>();
    let plan = plan_canonical_rustc_remap_args(&CanonicalRemapInput {
        compiler_path: Some(compiler_path),
        working_directory,
        stage_root: stage_text,
        declared_host_roots: &host_root_refs,
        existing_arguments: arguments,
        custom_rules: &[],
    })
    .map_err(|error| Error::Core(String::from(error.code())))?;
    if !plan.applicable || plan.rustc_args.is_empty() {
        return Ok(arguments.to_vec());
    }
    let mut combined = Vec::with_capacity(arguments.len().saturating_add(plan.rustc_args.len()));
    combined.extend_from_slice(arguments);
    combined.extend(plan.rustc_args);
    Ok(combined)
}

/// Evaluate staged compiler outputs against [`ArtifactEntropyGatePolicy`] using
/// bounded non-symlink reads and the pure `#![no_std]` entropy gate evaluator.
pub fn evaluate_staged_outputs_entropy_gate(
    policy: ArtifactEntropyGatePolicy,
    stage_root: &Path,
    contracts: &[WrapperOutputContract],
    forbidden_prefixes: &[&str],
) -> Result<ArtifactEntropyGateOutcome, Error> {
    if policy == ArtifactEntropyGatePolicy::Disabled {
        return Ok(evaluate_artifact_entropy_gate(policy, &[], forbidden_prefixes));
    }
    let max_scan_bytes = u64::try_from(crunch_rust_cache_core::repro_diff::MAX_ARTIFACT_BYTES)
        .map_err(|_| Error::Bound("rustc-wrapper-entropy-scan-limit-unrepresentable".to_string()))?;
    let mut loaded = Vec::with_capacity(contracts.len());
    for contract in contracts {
        let staged_path = stage_root.join(&contract.staged_relative_path);
        let limit = contract.max_bytes.min(max_scan_bytes);
        let bytes = read_file_bounded(&staged_path, limit, "entropy-gate-staged-output")?;
        loaded.push((contract.staged_relative_path.as_str(), bytes));
    }
    let candidates = loaded
        .iter()
        .map(|(relative_path, bytes)| ArtifactEntropyCandidate {
            relative_path,
            bytes: bytes.as_slice(),
        })
        .collect::<Vec<_>>();
    Ok(evaluate_artifact_entropy_gate(policy, &candidates, forbidden_prefixes))
}

fn canonicalize_staged_archive_outputs_if_enabled(
    context: &DaemonContext,
    request: &WrapperRequest,
    manifest: &WrapperInvocationManifest,
    stage_root: &Path,
    output: &CompilerOutput,
) -> Result<ShellStep<Option<VerifiedArtifacts>>, Error> {
    if !context.policy.auto_artifact_canonicalization_enabled() {
        return Ok(ShellStep::Continue(None));
    }
    let archives_enabled = context.policy.auto_archive_canonicalization_enabled();
    let elf_enabled = context.policy.canonicalize_elf_outputs;
    let archive_failure_reason = if context.policy.canonicalize_archive_outputs {
        ARCHIVE_CANONICALIZATION_FAILED_REASON_CODE
    } else {
        AR_CANONICALIZATION_FAILED_REASON_CODE
    };
    let (any_changed, failure_reason) = match canonicalize_staged_outputs(
        stage_root,
        &manifest.input.output_contracts,
        archives_enabled,
        elf_enabled,
    ) {
        Ok(any_changed) => (
            any_changed,
            if archives_enabled {
                archive_failure_reason
            } else {
                ELF_CANONICALIZATION_FAILED_REASON_CODE
            },
        ),
        Err(StagedCanonicalizeFailure::Elf) => {
            let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                class: WrapperBypassClass::PolicyRejected,
                observed_compiler_status: output.status,
                compiler_executed: true,
                reason: ELF_CANONICALIZATION_FAILED_REASON_CODE,
            })?;
            return Ok(ShellStep::Respond(response));
        }
        Err(StagedCanonicalizeFailure::Archive) => {
            let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                class: WrapperBypassClass::PolicyRejected,
                observed_compiler_status: output.status,
                compiler_executed: true,
                reason: archive_failure_reason,
            })?;
            return Ok(ShellStep::Respond(response));
        }
    };
    if !any_changed {
        return Ok(ShellStep::Continue(None));
    }
    let reverified = match verify_staged_outputs(stage_root, &manifest.input.output_contracts, &manifest.input.limits) {
        Ok(verified) => verified,
        Err(_error) => {
            let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                class: WrapperBypassClass::OutputContractUnsupported,
                observed_compiler_status: output.status,
                compiler_executed: true,
                reason: failure_reason,
            })?;
            return Ok(ShellStep::Respond(response));
        }
    };
    Ok(ShellStep::Continue(Some(reverified)))
}

#[derive(Debug)]
enum StagedCanonicalizeFailure {
    Archive,
    Elf,
}

#[cfg(test)]
fn canonicalize_staged_archive_outputs(stage_root: &Path, contracts: &[WrapperOutputContract]) -> Result<bool, Error> {
    canonicalize_staged_outputs(stage_root, contracts, true, false)
        .map_err(|_| Error::Core(ARCHIVE_CANONICALIZATION_FAILED_REASON_CODE.to_string()))
}

#[cfg(test)]
fn canonicalize_staged_elf_outputs(stage_root: &Path, contracts: &[WrapperOutputContract]) -> Result<bool, Error> {
    canonicalize_staged_outputs(stage_root, contracts, false, true)
        .map_err(|_| Error::Core(ELF_CANONICALIZATION_FAILED_REASON_CODE.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StagedCanonicalizeKind {
    Archive,
    Elf64Le,
}

fn detect_staged_canonicalize_kind(
    prefix: &[u8],
    archives_enabled: bool,
    elf_enabled: bool,
) -> Option<StagedCanonicalizeKind> {
    // Explicitly opt in ONLY to archive formats (`ar`, `zip`, `gzip`, `ustar`) and ELF64 LE
    // so non-opted-in formats (such as Mach-O 64-bit LE, including code-signed Darwin binaries)
    // are never mutated or rejected under `archives_enabled` / `elf_enabled`.
    if elf_enabled && has_elf64_le_header(prefix) {
        return Some(StagedCanonicalizeKind::Elf64Le);
    }
    if archives_enabled {
        match detect_archive_format(prefix) {
            Some(ArchiveFormat::Ar | ArchiveFormat::Zip | ArchiveFormat::Gzip) => {
                return Some(StagedCanonicalizeKind::Archive);
            }
            Some(ArchiveFormat::UstarTar) if !has_macho64_le_header(prefix) => {
                return Some(StagedCanonicalizeKind::Archive);
            }
            Some(ArchiveFormat::UstarTar) | None => {}
        }
    }
    None
}

fn canonicalize_staged_outputs(
    stage_root: &Path,
    contracts: &[WrapperOutputContract],
    archives_enabled: bool,
    elf_enabled: bool,
) -> Result<bool, StagedCanonicalizeFailure> {
    let default_failure = || {
        if archives_enabled {
            StagedCanonicalizeFailure::Archive
        } else {
            StagedCanonicalizeFailure::Elf
        }
    };
    let max_artifact_bytes =
        u64::try_from(crunch_rust_cache_core::repro_diff::MAX_ARTIFACT_BYTES).map_err(|_| default_failure())?;
    let mut any_changed = false;
    for contract in contracts {
        let staged_path = stage_root.join(&contract.staged_relative_path);
        let metadata = fs::symlink_metadata(&staged_path).map_err(|_| default_failure())?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            return Err(default_failure());
        }
        let prefix = read_staged_file_prefix(&staged_path).map_err(|_| default_failure())?;
        let Some(kind) = detect_staged_canonicalize_kind(&prefix, archives_enabled, elf_enabled) else {
            continue;
        };
        let format_failure = || match kind {
            StagedCanonicalizeKind::Elf64Le => StagedCanonicalizeFailure::Elf,
            StagedCanonicalizeKind::Archive => StagedCanonicalizeFailure::Archive,
        };
        let limit = contract.max_bytes.min(max_artifact_bytes);
        let bytes = read_file_bounded(&staged_path, limit, "canonicalize-archive-staged-output")
            .map_err(|_| format_failure())?;
        let (canonical_bytes, changed) = match kind {
            StagedCanonicalizeKind::Archive => {
                let Some((out, report)) = canonicalize_if_known_archive(&bytes, ArCanonicalizeOptions {
                    sort_regular_members: true,
                })
                .map_err(|_| format_failure())?
                else {
                    continue;
                };
                (out, report.changed)
            }
            StagedCanonicalizeKind::Elf64Le => {
                let (out, report) = canonicalize_elf64_le_build_id(&bytes).map_err(|_| format_failure())?;
                (out, report.changed)
            }
        };
        if !changed {
            continue;
        }
        let canonical_len = u64::try_from(canonical_bytes.len()).map_err(|_| format_failure())?;
        if canonical_len > contract.max_bytes {
            return Err(format_failure());
        }
        replace_staged_file_atomic(&staged_path, &canonical_bytes, metadata.permissions())
            .map_err(|_| format_failure())?;
        any_changed = true;
    }
    Ok(any_changed)
}

fn read_staged_file_prefix(path: &Path) -> Result<Vec<u8>, Error> {
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path).map_err(
        |source| Error::Io {
            context: "open-canonicalize-archive-magic".to_string(),
            source,
        },
    )?;
    let mut prefix = [0u8; ARCHIVE_DETECT_PREFIX_BYTES];
    let mut filled = 0usize;
    while filled < prefix.len() {
        let count = file.read(&mut prefix[filled..]).map_err(|source| Error::Io {
            context: "read-canonicalize-archive-magic".to_string(),
            source,
        })?;
        if count == 0 {
            break;
        }
        filled = filled.saturating_add(count);
    }
    Ok(prefix[..filled].to_vec())
}

fn replace_staged_file_atomic(staged_path: &Path, bytes: &[u8], permissions: fs::Permissions) -> Result<(), Error> {
    let parent = staged_path
        .parent()
        .ok_or_else(|| Error::Policy("canonicalize-ar-staged-parent-missing".to_string()))?;
    let mut temp = Builder::new().prefix(".canonical-ar-").tempfile_in(parent).map_err(|source| Error::Io {
        context: "create-canonicalize-ar-temp".to_string(),
        source,
    })?;
    temp.as_file_mut().write_all(bytes).map_err(|source| Error::Io {
        context: "write-canonicalize-ar-temp".to_string(),
        source,
    })?;
    temp.as_file_mut().sync_all().map_err(|source| Error::Io {
        context: "sync-canonicalize-ar-temp".to_string(),
        source,
    })?;
    fs::set_permissions(temp.path(), permissions).map_err(|source| Error::Io {
        context: "chmod-canonicalize-ar-temp".to_string(),
        source,
    })?;
    temp.persist(staged_path).map_err(|error| Error::Io {
        context: "persist-canonicalize-ar-staged".to_string(),
        source: error.error,
    })?;
    Ok(())
}

fn enforce_post_compile_entropy_gate(
    context: &DaemonContext,
    request: &WrapperRequest,
    manifest: &WrapperInvocationManifest,
    stage_root: &Path,
    output: &CompilerOutput,
) -> Result<Option<WrapperResponse>, Error> {
    let policy = context.policy.entropy_gate_policy;
    if policy == ArtifactEntropyGatePolicy::Disabled {
        return Ok(None);
    }
    let stage_text =
        stage_root.to_str().ok_or_else(|| Error::Policy("rustc-wrapper-stage-path-not-utf8".to_string()))?;
    let extra_roots =
        collect_declared_host_roots(&request.input.working_directory, stage_text, &manifest.input.declared_inputs);
    let mut forbidden = Vec::with_capacity(extra_roots.len().saturating_add(2));
    forbidden.push(request.input.working_directory.as_str());
    forbidden.push(stage_text);
    for root in &extra_roots {
        forbidden.push(root.as_str());
    }
    let outcome =
        match evaluate_staged_outputs_entropy_gate(policy, stage_root, &manifest.input.output_contracts, &forbidden) {
            Ok(outcome) => outcome,
            Err(_error) => {
                if policy == ArtifactEntropyGatePolicy::FailClosed {
                    let response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
                        class: WrapperBypassClass::PolicyRejected,
                        observed_compiler_status: output.status,
                        compiler_executed: true,
                        reason: ARTIFACT_ENTROPY_LEAK_REASON_CODE,
                    })?;
                    return Ok(Some(response));
                }
                return Ok(None);
            }
        };
    if outcome.is_blocked() {
        let reason = outcome.reason_code.as_deref().unwrap_or(ARTIFACT_ENTROPY_LEAK_REASON_CODE);
        let mut response = runtime_failure_response(context, request, manifest, RuntimeFailureInput {
            class: WrapperBypassClass::PolicyRejected,
            observed_compiler_status: output.status,
            compiler_executed: true,
            reason,
        })?;
        let dwarf_diag = format_entropy_gate_dwarf_diagnostics(&outcome);
        if !dwarf_diag.is_empty() {
            append_bounded_diagnostic_lines(&mut response, &dwarf_diag, context.policy.max_response_bytes);
        }
        return Ok(Some(response));
    }
    if !outcome.is_clean() {
        eprintln!(
            "mantle-rust-cache-daemon:advisory:{ARTIFACT_ENTROPY_LEAK_REASON_CODE}:findings={}:dwarf_leaks={}",
            outcome.total_finding_count, outcome.total_dwarf_leak_count
        );
        let dwarf_diag = format_entropy_gate_dwarf_diagnostics(&outcome);
        if !dwarf_diag.is_empty() {
            eprint!("{dwarf_diag}");
        }
    }
    Ok(None)
}

fn append_bounded_diagnostic_lines(response: &mut WrapperResponse, diagnostics: &str, max_response_bytes: u64) {
    for line in diagnostics.lines() {
        let mut candidate = response.clone();
        candidate.stderr.extend_from_slice(line.as_bytes());
        candidate.stderr.push(b'\n');
        if validate_wrapper_response(&candidate, max_response_bytes).is_ok() {
            *response = candidate;
        } else {
            break;
        }
    }
}

fn collect_declared_host_roots(
    working_directory: &str,
    stage_root: &str,
    declared_inputs: &[DeclaredInput],
) -> Vec<String> {
    let normalized_work = working_directory.trim_end_matches('/');
    let normalized_stage = stage_root.trim_end_matches('/');
    let mut roots = BTreeSet::new();
    for input in declared_inputs {
        let candidate = match input.kind {
            DeclaredInputKind::Directory => input.path.as_str(),
            DeclaredInputKind::File => Path::new(&input.path).parent().and_then(Path::to_str).unwrap_or(""),
        };
        let normalized = candidate.trim_end_matches('/');
        if normalized.is_empty() || normalized == "/" {
            continue;
        }
        if is_deterministic_store_path(normalized) {
            continue;
        }
        // Skip paths already covered by working_directory or stage_root, and
        // skip strict ancestors of either so /build/in/<idx> never shadows
        // /build/work or /build/out.
        if path_contains_or_equals(normalized_work, normalized)
            || path_contains_or_equals(normalized_stage, normalized)
            || path_contains_or_equals(normalized, normalized_work)
            || path_contains_or_equals(normalized, normalized_stage)
        {
            continue;
        }
        roots.insert(normalized.to_string());
    }
    roots.into_iter().collect()
}

fn is_deterministic_store_path(path: &str) -> bool {
    path_contains_or_equals("/nix/store", path) || path_contains_or_equals(STORE_PREFIX, path)
}

fn path_contains_or_equals(parent: &str, child: &str) -> bool {
    child == parent || child.strip_prefix(parent).is_some_and(|rest| rest.starts_with('/'))
}

fn verify_manifest_runtime(
    context: &DaemonContext,
    request: &WrapperRequest,
    manifest: &WrapperInvocationManifest,
) -> Result<Option<WrapperBypassClass>, Error> {
    assert!(!request.request_ref.is_empty());
    assert!(!context.policy.policy_id.is_empty());
    validate_wrapper_manifest(manifest).map_err(|error| Error::Core(String::from(error.code())))?;
    if manifest.input.policy_id != context.policy.policy_id {
        return Ok(Some(WrapperBypassClass::PolicyRejected));
    }
    if manifest.input.readable_roots != context.policy.readable_roots {
        return Ok(Some(WrapperBypassClass::EffectPolicyUnsupported));
    }
    if manifest.input.writable_roots != context.policy.writable_roots {
        return Ok(Some(WrapperBypassClass::EffectPolicyUnsupported));
    }
    if manifest.input.effects != context.policy.effects || manifest.input.limits != context.policy.limits {
        return Ok(Some(WrapperBypassClass::EffectPolicyUnsupported));
    }
    if !path_is_within_roots(&manifest.input.working_directory, &context.policy.readable_roots) {
        return Ok(Some(WrapperBypassClass::InputOutOfRoot));
    }
    let is_manifest_path_admitted = request
        .input
        .manifest_path
        .as_ref()
        .is_some_and(|path| path_is_within_roots(path, &context.policy.readable_roots));
    if !is_manifest_path_admitted {
        return Ok(Some(WrapperBypassClass::InputOutOfRoot));
    }
    let compiler_input = manifest.input.declared_inputs.iter().find(|input| input.role == "compiler");
    let Some(compiler_input) = compiler_input else {
        return Ok(Some(WrapperBypassClass::InputMissing));
    };
    if compiler_input.path != manifest.input.real_compiler_path {
        return Ok(Some(WrapperBypassClass::ManifestIdentityMismatch));
    }
    if compiler_input.digest_blake3 != manifest.input.action.input.compiler_digest_blake3 {
        return Ok(Some(WrapperBypassClass::ManifestIdentityMismatch));
    }
    for input in &manifest.input.declared_inputs {
        if !verify_declared_input(input, manifest.input.limits.artifact_bytes)? {
            return Ok(Some(WrapperBypassClass::InputChanged));
        }
    }
    if request.input.output_contracts != manifest.input.output_contracts {
        return Ok(Some(WrapperBypassClass::OutputContractUnsupported));
    }
    assert_eq!(manifest.input.policy_id, context.policy.policy_id);
    Ok(None)
}

fn verify_declared_input(input: &DeclaredInput, limit: u64) -> Result<bool, Error> {
    assert!(!input.path.is_empty());
    assert!(limit > 0);
    let path = Path::new(&input.path);
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(Error::Io {
                context: "stat-declared-input".to_string(),
                source,
            });
        }
    };
    let has_expected_kind = match input.kind {
        DeclaredInputKind::File => metadata.file_type().is_file(),
        DeclaredInputKind::Directory => metadata.file_type().is_dir(),
    };
    if !has_expected_kind {
        return Ok(false);
    }
    let digest = declared_input_digest_blake3(path, input.kind, limit)?;
    assert!(!digest.is_empty());
    Ok(digest == input.digest_blake3)
}

fn should_replace_existing_outputs(policy: &WrapperDaemonPolicy, request: &WrapperRequest) -> bool {
    policy.replace_existing_outputs || (policy.synthesize_cargo_contracts && request.input.manifest_path.is_none())
}

fn outputs_are_admissible(policy: &WrapperDaemonPolicy, contracts: &[WrapperOutputContract]) -> bool {
    outputs_are_admissible_with_replace(policy, contracts, policy.replace_existing_outputs)
}

fn outputs_are_admissible_with_replace(
    policy: &WrapperDaemonPolicy,
    contracts: &[WrapperOutputContract],
    replace_existing: bool,
) -> bool {
    if contracts.is_empty() || contracts.len() > crunch_rust_cache_core::wrapper::MAX_WRAPPER_OUTPUTS {
        return false;
    }
    for contract in contracts {
        if !path_is_within_roots(&contract.destination_path, &policy.writable_roots) {
            return false;
        }
        if !output_parent_is_admitted(&contract.destination_path, &policy.writable_roots) {
            return false;
        }
        let destination = Path::new(&contract.destination_path);
        match fs::symlink_metadata(destination) {
            Ok(metadata) => {
                if !replace_existing {
                    return false;
                }
                if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                    return false;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    common_destination_parent(contracts).is_ok()
}

fn enforcement_is_available(policy: &WrapperDaemonPolicy) -> bool {
    let is_bwrap =
        Path::new(&policy.sandbox_program).file_name().and_then(|name| name.to_str()) == Some(BWRAP_BASENAME);
    if !is_bwrap && !cfg!(test) {
        return false;
    }
    let metadata = fs::symlink_metadata(&policy.sandbox_program);
    let Ok(metadata) = metadata else {
        return false;
    };
    if !metadata.file_type().is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return false;
    }
    let digest = hash_file_bounded(
        Path::new(&policy.sandbox_program),
        crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES,
    );
    digest.is_ok_and(|value| value == policy.sandbox_program_blake3)
}

fn verify_staged_outputs(
    stage_root: &Path,
    contracts: &[WrapperOutputContract],
    limits: &crunch_rust_cache_core::wrapper::WrapperResourceLimits,
) -> Result<VerifiedArtifacts, Error> {
    validate_staged_output_set(stage_root, contracts)?;
    let mut total_bytes = 0_u64;
    let mut digests = Vec::with_capacity(contracts.len());
    for contract in contracts {
        let path = stage_root.join(&contract.staged_relative_path);
        let metadata = fs::symlink_metadata(&path).map_err(|source| Error::Io {
            context: "stat-staged-output".to_string(),
            source,
        })?;
        if contract.kind != WrapperArtifactKind::File || !metadata.file_type().is_file() {
            return Err(Error::Policy("rustc-wrapper-staged-output-kind-invalid".to_string()));
        }
        if metadata.len() > contract.max_bytes {
            return Err(Error::Bound("rustc-wrapper-staged-output-too-large".to_string()));
        }
        let is_executable = metadata.permissions().mode() & 0o111 != 0;
        if is_executable != contract.executable {
            return Err(Error::Policy("rustc-wrapper-staged-output-mode-mismatch".to_string()));
        }
        total_bytes = total_bytes
            .checked_add(metadata.len())
            .ok_or_else(|| Error::Bound("rustc-wrapper-artifact-bytes-overflow".to_string()))?;
        if total_bytes > limits.artifact_bytes {
            return Err(Error::Bound("rustc-wrapper-artifact-limit-exceeded".to_string()));
        }
        digests.push(hash_file_bounded(&path, contract.max_bytes)?);
    }
    assert_eq!(digests.len(), contracts.len());
    assert!(total_bytes <= limits.artifact_bytes);
    Ok(VerifiedArtifacts { digests })
}

fn validate_staged_output_set(stage_root: &Path, contracts: &[WrapperOutputContract]) -> Result<(), Error> {
    assert!(!contracts.is_empty());
    assert!(!stage_root.as_os_str().is_empty());
    let expected = contracts
        .iter()
        .map(|contract| PathBuf::from(&contract.staged_relative_path))
        .collect::<BTreeSet<_>>();
    let mut files = BTreeSet::new();
    let mut pending = vec![stage_root.to_path_buf()];
    for _ in 0..MAX_STAGED_TREE_ENTRIES {
        let Some(directory) = pending.pop() else {
            break;
        };
        let read_dir = fs::read_dir(&directory).map_err(|source| Error::Io {
            context: "read-staged-output-directory".to_string(),
            source,
        })?;
        let mut entries = Vec::with_capacity(MAX_STAGED_TREE_ENTRIES);
        for entry in read_dir.take(MAX_STAGED_TREE_ENTRIES.checked_add(1).unwrap_or(MAX_STAGED_TREE_ENTRIES)) {
            entries.push(entry.map_err(|source| Error::Io {
                context: "read-staged-output-entry".to_string(),
                source,
            })?);
        }
        if entries.len() > MAX_STAGED_TREE_ENTRIES {
            return Err(Error::Bound("rustc-wrapper-staged-tree-entry-limit-exceeded".to_string()));
        }
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let metadata = fs::symlink_metadata(entry.path()).map_err(|source| Error::Io {
                context: "stat-staged-output-entry".to_string(),
                source,
            })?;
            if metadata.file_type().is_symlink() {
                return Err(Error::Policy("rustc-wrapper-staged-output-symlink-rejected".to_string()));
            }
            if metadata.file_type().is_dir() {
                pending.push(entry.path());
            } else if metadata.file_type().is_file() {
                let relative = entry
                    .path()
                    .strip_prefix(stage_root)
                    .map_err(|_| Error::Policy("rustc-wrapper-staged-output-outside-stage".to_string()))?
                    .to_path_buf();
                files.insert(relative);
            } else {
                return Err(Error::Policy("rustc-wrapper-staged-output-kind-invalid".to_string()));
            }
            if pending.len().checked_add(files.len()).is_none_or(|count| count > MAX_STAGED_TREE_ENTRIES) {
                return Err(Error::Bound("rustc-wrapper-staged-tree-entry-limit-exceeded".to_string()));
            }
        }
    }
    if !pending.is_empty() {
        return Err(Error::Bound("rustc-wrapper-staged-tree-entry-limit-exceeded".to_string()));
    }
    if files != expected {
        return Err(Error::Policy("rustc-wrapper-staged-output-set-mismatch".to_string()));
    }
    assert_eq!(files.len(), contracts.len());
    Ok(())
}

#[cfg(test)]
fn commit_staged_outputs(stage_root: &Path, contracts: &[WrapperOutputContract]) -> Result<(), Error> {
    commit_staged_outputs_with_policy(stage_root, contracts, false)
}

fn commit_staged_outputs_with_policy(
    stage_root: &Path,
    contracts: &[WrapperOutputContract],
    replace_existing: bool,
) -> Result<(), Error> {
    assert!(!stage_root.as_os_str().is_empty());
    assert!(!contracts.is_empty());
    let common_parent = common_destination_parent(contracts)?;
    let parent_fd = open_verified_output_parent_dir(&common_parent)?;
    let parent_text = common_parent
        .to_str()
        .ok_or_else(|| Error::Policy("rustc-wrapper-output-parent-not-utf8".to_string()))?;
    let stage_text =
        stage_root.to_str().ok_or_else(|| Error::Policy("rustc-wrapper-stage-path-not-utf8".to_string()))?;

    if replace_existing {
        return commit_staged_outputs_atomic_replace(
            stage_root,
            stage_text,
            &common_parent,
            parent_text,
            &parent_fd,
            contracts,
        );
    }

    let mut committed: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(contracts.len());
    for contract in contracts {
        let source = stage_root.join(&contract.staged_relative_path);
        let destination = Path::new(&contract.destination_path);
        if path_entry_exists(destination) {
            rollback_committed(&committed)?;
            return Err(Error::Policy("rustc-wrapper-output-destination-exists".to_string()));
        }
        if contract.staged_relative_path.ends_with(".d") {
            let temp = match stage_relocalized_dep_info_in_parent(
                &source,
                contract,
                stage_text,
                &common_parent,
                parent_text,
            ) {
                Ok(temp) => temp,
                Err(error) => {
                    rollback_committed(&committed)?;
                    return Err(error);
                }
            };
            if let Err(source_error) = rename_noreplace(temp.path(), destination) {
                drop(temp);
                rollback_committed(&committed)?;
                return Err(Error::Io {
                    context: "commit-staged-output".to_string(),
                    source: source_error,
                });
            }
            let _ = temp.into_temp_path().keep();
            committed.push((destination.to_path_buf(), None));
        } else {
            if let Err(source_error) = rename_noreplace(&source, destination) {
                rollback_committed(&committed)?;
                return Err(Error::Io {
                    context: "commit-staged-output".to_string(),
                    source: source_error,
                });
            }
            committed.push((destination.to_path_buf(), Some(source)));
        }
    }
    assert_eq!(committed.len(), contracts.len());
    Ok(())
}

fn commit_staged_outputs_atomic_replace(
    stage_root: &Path,
    stage_text: &str,
    common_parent: &Path,
    parent_text: &str,
    parent_fd: &OwnedFd,
    contracts: &[WrapperOutputContract],
) -> Result<(), Error> {
    let mut staged_temps = Vec::with_capacity(contracts.len());
    for contract in contracts {
        let destination = Path::new(&contract.destination_path);
        let dest_name = destination
            .file_name()
            .ok_or_else(|| Error::Policy("rustc-wrapper-output-filename-missing".to_string()))?;
        let dest_cstr = CString::new(dest_name.as_bytes())
            .map_err(|_| Error::Policy("rustc-wrapper-output-filename-invalid".to_string()))?;
        verify_destination_absent_or_regular_file(parent_fd, &dest_cstr)?;

        let source = stage_root.join(&contract.staged_relative_path);
        let temp = if contract.staged_relative_path.ends_with(".d") {
            stage_relocalized_dep_info_in_parent(&source, contract, stage_text, common_parent, parent_text)?
        } else {
            stage_regular_output_in_parent(&source, contract, common_parent)?
        };
        let temp_name = temp
            .path()
            .file_name()
            .ok_or_else(|| Error::Policy("rustc-wrapper-temp-filename-missing".to_string()))?;
        let temp_cstr = CString::new(temp_name.as_bytes())
            .map_err(|_| Error::Policy("rustc-wrapper-temp-filename-invalid".to_string()))?;
        staged_temps.push((temp, temp_cstr, dest_cstr));
    }

    for (temp, temp_cstr, dest_cstr) in staged_temps {
        verify_destination_absent_or_regular_file(parent_fd, &dest_cstr)?;
        renameat_replace(parent_fd, &temp_cstr, &dest_cstr).map_err(|source| Error::Io {
            context: "commit-staged-output".to_string(),
            source,
        })?;
        let _ = temp.into_temp_path().keep();
    }
    Ok(())
}

fn open_verified_output_parent_dir(parent: &Path) -> Result<OwnedFd, Error> {
    let metadata = fs::symlink_metadata(parent).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            Error::Policy("rustc-wrapper-output-parent-absent".to_string())
        } else {
            Error::Io {
                context: "stat-output-parent".to_string(),
                source,
            }
        }
    })?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(Error::Policy("rustc-wrapper-output-parent-symlink-rejected".to_string()));
    }
    let parent_cstr = CString::new(parent.as_os_str().as_bytes())
        .map_err(|_| Error::Policy("rustc-wrapper-output-parent-invalid".to_string()))?;
    // SAFETY: `parent_cstr` is a valid NUL-terminated path and flags open a read-only
    // non-symlink directory descriptor.
    let raw = unsafe {
        libc::open(parent_cstr.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
    };
    if raw < 0 {
        return Err(Error::Io {
            context: "open-output-parent".to_string(),
            source: std::io::Error::last_os_error(),
        });
    }
    // SAFETY: `raw` is a newly opened owned file descriptor returned by `libc::open`.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn verify_destination_absent_or_regular_file(parent_fd: &OwnedFd, dest_cstr: &CString) -> Result<(), Error> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `parent_fd` is a valid open directory fd, `dest_cstr` is NUL-terminated, and `stat` is
    // valid.
    let rc = unsafe {
        libc::fstatat(parent_fd.as_raw_fd(), dest_cstr.as_ptr(), stat.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW)
    };
    if rc != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(());
        }
        return Err(Error::Io {
            context: "stat-output-destination".to_string(),
            source: error,
        });
    }
    // SAFETY: `libc::fstatat` succeeded and initialized `stat`.
    let st = unsafe { stat.assume_init() };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(Error::Policy("rustc-wrapper-output-destination-symlink-rejected".to_string()));
    }
    Ok(())
}

fn stage_relocalized_dep_info_in_parent(
    source: &Path,
    contract: &WrapperOutputContract,
    stage_text: &str,
    common_parent: &Path,
    parent_text: &str,
) -> Result<tempfile::NamedTempFile, Error> {
    let metadata = fs::symlink_metadata(source).map_err(|source_error| Error::Io {
        context: "commit-staged-output".to_string(),
        source: source_error,
    })?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(Error::Policy("rustc-wrapper-staged-output-kind-invalid".to_string()));
    }
    let raw = read_file_bounded(source, contract.max_bytes, "read-staged-dep-info")?;
    let canonical = canonicalize_dep_info_bytes(&raw, stage_text);
    let relocalized = relocalize_dep_info_bytes(&canonical, parent_text);
    write_temp_output_in_parent(common_parent, &relocalized, metadata.permissions())
}

fn stage_regular_output_in_parent(
    source: &Path,
    contract: &WrapperOutputContract,
    common_parent: &Path,
) -> Result<tempfile::NamedTempFile, Error> {
    let metadata = fs::symlink_metadata(source).map_err(|source_error| Error::Io {
        context: "commit-staged-output".to_string(),
        source: source_error,
    })?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(Error::Policy("rustc-wrapper-staged-output-kind-invalid".to_string()));
    }
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(source)
        .map_err(|source_error| Error::Io {
            context: "commit-staged-output".to_string(),
            source: source_error,
        })?;
    let mut temp = Builder::new()
        .prefix(".mantle-rustc-commit-")
        .suffix(TEMP_SUFFIX)
        .tempfile_in(common_parent)
        .map_err(|source_error| Error::Io {
            context: "create-output-commit-temp".to_string(),
            source: source_error,
        })?;
    let mut copied = 0_u64;
    let mut buffer = [0_u8; READ_BUFFER_BYTES];
    loop {
        let count = reader.read(&mut buffer).map_err(|source_error| Error::Io {
            context: "read-staged-output-commit".to_string(),
            source: source_error,
        })?;
        if count == 0 {
            break;
        }
        copied = copied
            .checked_add(
                u64::try_from(count).map_err(|_| Error::Bound("rustc-wrapper-output-size-overflow".to_string()))?,
            )
            .ok_or_else(|| Error::Bound("rustc-wrapper-output-size-overflow".to_string()))?;
        if copied > contract.max_bytes {
            return Err(Error::Bound("rustc-wrapper-staged-output-too-large".to_string()));
        }
        temp.as_file_mut().write_all(&buffer[..count]).map_err(|source_error| Error::Io {
            context: "write-output-commit-temp".to_string(),
            source: source_error,
        })?;
    }
    temp.as_file_mut().sync_all().map_err(|source_error| Error::Io {
        context: "sync-output-commit-temp".to_string(),
        source: source_error,
    })?;
    fs::set_permissions(temp.path(), metadata.permissions()).map_err(|source_error| Error::Io {
        context: "chmod-output-commit-temp".to_string(),
        source: source_error,
    })?;
    Ok(temp)
}

fn write_temp_output_in_parent(
    common_parent: &Path,
    bytes: &[u8],
    permissions: fs::Permissions,
) -> Result<tempfile::NamedTempFile, Error> {
    let mut temp = Builder::new()
        .prefix(".mantle-rustc-commit-")
        .suffix(TEMP_SUFFIX)
        .tempfile_in(common_parent)
        .map_err(|source_error| Error::Io {
            context: "create-output-commit-temp".to_string(),
            source: source_error,
        })?;
    temp.as_file_mut().write_all(bytes).map_err(|source_error| Error::Io {
        context: "write-output-commit-temp".to_string(),
        source: source_error,
    })?;
    temp.as_file_mut().sync_all().map_err(|source_error| Error::Io {
        context: "sync-output-commit-temp".to_string(),
        source: source_error,
    })?;
    fs::set_permissions(temp.path(), permissions).map_err(|source_error| Error::Io {
        context: "chmod-output-commit-temp".to_string(),
        source: source_error,
    })?;
    Ok(temp)
}

fn renameat_replace(parent_fd: &OwnedFd, source_name: &CString, destination_name: &CString) -> std::io::Result<()> {
    // SAFETY: `parent_fd` is a valid open directory fd and both names are valid NUL-terminated strings.
    let result = unsafe {
        libc::renameat(parent_fd.as_raw_fd(), source_name.as_ptr(), parent_fd.as_raw_fd(), destination_name.as_ptr())
    };
    if result == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

fn rename_noreplace(source: &Path, destination: &Path) -> std::io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: Both C strings are NUL-terminated path buffers that remain live
    // for this call. `AT_FDCWD` selects process-relative absolute paths, and
    // `RENAME_NOREPLACE` gives the required atomic no-clobber publication.
    let result = unsafe {
        libc::renameat2(libc::AT_FDCWD, source.as_ptr(), libc::AT_FDCWD, destination.as_ptr(), libc::RENAME_NOREPLACE)
    };
    if result == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

fn rollback_committed(committed: &[(PathBuf, Option<PathBuf>)]) -> Result<(), Error> {
    for (destination, source) in committed.iter().rev() {
        if let Some(source) = source {
            fs::rename(destination, source).map_err(|source_error| Error::Io {
                context: "rollback-staged-output".to_string(),
                source: source_error,
            })?;
        } else {
            fs::remove_file(destination).map_err(|source_error| Error::Io {
                context: "rollback-staged-output".to_string(),
                source: source_error,
            })?;
        }
    }
    assert!(committed.iter().all(|(destination, _source)| !destination.exists()));
    Ok(())
}

fn stage_root_for_request(request: &WrapperRequest, contracts: &[WrapperOutputContract]) -> Result<PathBuf, Error> {
    let parent = common_destination_parent(contracts)?;
    let digest = request
        .request_ref
        .rsplit('/')
        .next()
        .ok_or_else(|| Error::Protocol("rustc-wrapper-request-digest-missing".to_string()))?;
    let path = parent.join(format!(".mantle-rustc-{digest}.stage"));
    if path_entry_exists(&path) {
        return Err(Error::Policy("rustc-wrapper-stage-already-exists".to_string()));
    }
    assert!(path.starts_with(&parent));
    Ok(path)
}

fn common_destination_parent(contracts: &[WrapperOutputContract]) -> Result<PathBuf, Error> {
    let first = contracts.first().ok_or_else(|| Error::Policy("rustc-wrapper-output-contracts-empty".to_string()))?;
    let parent = Path::new(&first.destination_path)
        .parent()
        .ok_or_else(|| Error::Policy("rustc-wrapper-output-parent-missing".to_string()))?
        .to_path_buf();
    for contract in contracts.iter().skip(1) {
        if Path::new(&contract.destination_path).parent() != Some(parent.as_path()) {
            return Err(Error::Policy("rustc-wrapper-output-parents-differ".to_string()));
        }
    }
    assert!(
        contracts
            .iter()
            .all(|contract| Path::new(&contract.destination_path).parent() == Some(parent.as_path()))
    );
    Ok(parent)
}

fn resolve_client_compiler_path(compiler: &OsString, policy: &WrapperDaemonPolicy) -> Result<String, Error> {
    let raw = compiler.to_str().ok_or_else(|| Error::Policy("rustc-wrapper-compiler-path-not-utf8".to_string()))?;
    let candidate = if !raw.contains('/') {
        std::env::var_os("PATH")
            .and_then(|path_env| {
                std::env::split_paths(&path_env).map(|dir| dir.join(raw)).find(|joined| joined.is_file())
            })
            .unwrap_or_else(|| PathBuf::from(raw))
    } else {
        PathBuf::from(raw)
    };
    let resolved = if candidate.is_absolute()
        && fs::symlink_metadata(&candidate).is_ok_and(|meta| meta.file_type().is_symlink())
    {
        match fs::canonicalize(&candidate) {
            Ok(canonical)
                if canonical.is_file()
                    && canonical.to_str().is_some_and(|text| {
                        is_deterministic_store_path(text)
                            || policy.readable_roots.iter().any(|root| path_contains_or_equals(root, text))
                    }) =>
            {
                canonical
            }
            _ => candidate,
        }
    } else {
        candidate
    };
    resolved
        .to_str()
        .map(str::to_string)
        .ok_or_else(|| Error::Policy("rustc-wrapper-compiler-path-not-utf8".to_string()))
}

fn build_client_request(
    policy: &WrapperDaemonPolicy,
    compiler: &OsString,
    arguments: Vec<String>,
) -> Result<WrapperRequest, Error> {
    assert!(!arguments.is_empty());
    assert!(!policy.policy_id.is_empty());
    let real_compiler_path = resolve_client_compiler_path(compiler, policy)?;
    let manifest_path = resolve_manifest_path(&arguments)?;
    let manifest = manifest_path
        .as_ref()
        .map(|path| load_json_file::<WrapperInvocationManifest>(path, MAX_MANIFEST_BYTES, "wrapper-manifest"))
        .transpose()?;
    let expected_manifest_ref = std::env::var(WRAPPER_MANIFEST_REF_ENV)
        .ok()
        .or_else(|| manifest.as_ref().map(|value| value.manifest_ref.clone()));
    let working_directory = std::env::current_dir()
        .map_err(|source| Error::Io {
            context: "read-wrapper-working-directory".to_string(),
            source,
        })?
        .to_str()
        .ok_or_else(|| Error::Policy("rustc-wrapper-working-directory-not-utf8".to_string()))?
        .to_string();
    let output_contracts = match &manifest {
        Some(value) => value.input.output_contracts.clone(),
        None if policy.synthesize_cargo_contracts => {
            synthesize_cargo_output_contracts(&arguments, &working_directory, policy.limits.artifact_bytes)
                .map_err(|error| Error::Core(String::from(error.code())))?
        }
        None => return Err(Error::Policy("rustc-wrapper-manifest-missing".to_string())),
    };
    let synthesize_cargo = manifest.is_none() && policy.synthesize_cargo_contracts;
    let admitted_environment = admitted_environment(policy, synthesize_cargo)?;
    let manifest_path = manifest_path
        .as_ref()
        .map(|path| {
            path.to_str()
                .map(str::to_string)
                .ok_or_else(|| Error::Policy("rustc-wrapper-manifest-path-not-utf8".to_string()))
        })
        .transpose()?;
    seal_wrapper_request(WrapperRequestInput {
        manifest_path,
        expected_manifest_ref,
        real_compiler_path,
        arguments,
        admitted_environment,
        working_directory,
        output_contracts,
    })
    .map_err(|error| Error::Core(String::from(error.code())))
}

fn resolve_manifest_path(arguments: &[String]) -> Result<Option<PathBuf>, Error> {
    assert!(!arguments.is_empty());
    if let Some(path) = std::env::var_os(WRAPPER_MANIFEST_ENV) {
        return Ok(Some(PathBuf::from(path)));
    }
    let Some(directory) = std::env::var_os(WRAPPER_MANIFEST_DIR_ENV) else {
        return Ok(None);
    };
    let digest = arguments_identity_blake3(arguments).map_err(|error| Error::Core(String::from(error.code())))?;
    let path = PathBuf::from(directory).join(format!("{digest}{RECEIPT_SUFFIX}"));
    assert!(path.file_name().is_some());
    Ok(Some(path))
}

fn is_synthesized_cargo_env_var(name: &str) -> bool {
    matches!(
        name,
        "CARGO_CRATE_NAME"
            | "CARGO_BIN_NAME"
            | "CARGO_MANIFEST_DIR"
            | "CARGO_MANIFEST_PATH"
            | "CARGO_PRIMARY_PACKAGE"
            | "CARGO_TARGET_TMPDIR"
            | "OUT_DIR"
    ) || name.starts_with("CARGO_PKG_")
        || name.starts_with("CARGO_CFG_")
}

fn admitted_environment(
    policy: &WrapperDaemonPolicy,
    synthesize_cargo: bool,
) -> Result<BTreeMap<String, String>, Error> {
    let mut environment = policy
        .allowed_environment
        .iter()
        .filter_map(|name| std::env::var(name).ok().map(|value| (name.clone(), value)))
        .collect::<BTreeMap<_, _>>();
    if synthesize_cargo {
        for (name, value) in std::env::vars() {
            if environment.len() >= crunch_rust_cache_core::wrapper::MAX_WRAPPER_ENVIRONMENT {
                break;
            }
            if is_synthesized_cargo_env_var(&name)
                && value.len() <= crunch_rust_cache_core::wrapper::MAX_WRAPPER_STRING_BYTES
                && !value.contains('\0')
            {
                environment.entry(name).or_insert(value);
            }
        }
    }
    if environment.len() > crunch_rust_cache_core::wrapper::MAX_WRAPPER_ENVIRONMENT {
        return Err(Error::Bound("rustc-wrapper-environment-limit-exceeded".to_string()));
    }
    assert!(environment.keys().all(|name| policy.allowed_environment.binary_search(name).is_ok()
        || (synthesize_cargo && is_synthesized_cargo_env_var(name))));
    Ok(environment)
}

fn request_daemon(policy: &WrapperDaemonPolicy, request: &WrapperRequest) -> Result<WrapperResponse, Error> {
    assert!(!policy.socket_path.is_empty());
    assert!(!request.request_ref.is_empty());
    let mut stream = UnixStream::connect(&policy.socket_path).map_err(|source| Error::Io {
        context: "connect-daemon-socket".to_string(),
        source,
    })?;
    let timeout_millis = Some(Duration::from_millis(policy.limits.elapsed_millis));
    stream.set_read_timeout(timeout_millis).map_err(|source| Error::Io {
        context: "set-daemon-read-timeout".to_string(),
        source,
    })?;
    stream.set_write_timeout(timeout_millis).map_err(|source| Error::Io {
        context: "set-daemon-write-timeout".to_string(),
        source,
    })?;
    write_frame(&mut stream, request, policy.max_request_bytes)?;
    stream.flush().map_err(|source| Error::Io {
        context: "flush-wrapper-request".to_string(),
        source,
    })?;
    stream.shutdown(Shutdown::Write).map_err(|source| Error::Io {
        context: "finish-wrapper-request".to_string(),
        source,
    })?;
    let response = read_frame::<WrapperResponse>(&mut stream, policy.max_response_bytes)?;
    validate_wrapper_response(&response, policy.max_response_bytes)
        .map_err(|error| Error::Core(String::from(error.code())))?;
    if response.request_ref != request.request_ref {
        return Err(Error::Protocol("rustc-wrapper-response-request-mismatch".to_string()));
    }
    assert_eq!(response.request_ref, request.request_ref);
    Ok(response)
}

fn finish_client_response(
    policy: &WrapperDaemonPolicy,
    compiler: &OsString,
    request: &WrapperRequest,
    response: WrapperResponse,
) -> Result<i32, Error> {
    assert_eq!(response.request_ref, request.request_ref, "daemon response must belong to this request");
    if response.disposition == WrapperDisposition::Bypass {
        return run_direct_compiler_strings(compiler, &request.input.arguments);
    }
    assert_eq!(
        response.bypass_class.is_some(),
        response.disposition == WrapperDisposition::Rejected,
        "non-bypass responses classify only rejections"
    );
    std::io::stdout().write_all(&response.stdout).map_err(|source| Error::Io {
        context: "write-wrapper-stdout".to_string(),
        source,
    })?;
    std::io::stderr().write_all(&response.stderr).map_err(|source| Error::Io {
        context: "write-wrapper-stderr".to_string(),
        source,
    })?;
    if response.disposition == WrapperDisposition::Rejected
        && policy.failure_mode == WrapperFailureMode::FailOpen
        && !response.reason_codes.iter().any(|reason| is_fail_closed_gate_reason(reason))
    {
        return run_direct_compiler_strings(compiler, &request.input.arguments);
    }
    Ok(response.compiler_status)
}

fn finish_client_failure(
    policy: &WrapperDaemonPolicy,
    compiler: &OsString,
    arguments: &[String],
    error: Error,
) -> Result<i32, Error> {
    if policy.failure_mode == WrapperFailureMode::FailOpen {
        eprintln!("mantle-rustc-wrapper:bypass:{error}");
        return run_direct_compiler_strings(compiler, arguments);
    }
    eprintln!("mantle-rustc-wrapper:rejected:{error}");
    Ok(EXIT_PROTOCOL_FAILURE)
}

fn finish_client_failure_os(
    policy: &WrapperDaemonPolicy,
    compiler: &OsString,
    arguments: &[OsString],
    error: Error,
) -> Result<i32, Error> {
    if policy.failure_mode == WrapperFailureMode::FailOpen {
        eprintln!("mantle-rustc-wrapper:bypass:{error}");
        return run_direct_compiler(compiler, arguments);
    }
    eprintln!("mantle-rustc-wrapper:rejected:{error}");
    Ok(EXIT_PROTOCOL_FAILURE)
}

fn run_direct_compiler(compiler: &OsString, arguments: &[OsString]) -> Result<i32, Error> {
    let status = Command::new(compiler).args(arguments).status().map_err(|source| Error::Io {
        context: "execute-direct-compiler".to_string(),
        source,
    })?;
    Ok(exit_code(status))
}

fn run_direct_compiler_strings(compiler: &OsString, arguments: &[String]) -> Result<i32, Error> {
    let status = Command::new(compiler).args(arguments).status().map_err(|source| Error::Io {
        context: "execute-direct-compiler".to_string(),
        source,
    })?;
    Ok(exit_code(status))
}

fn split_wrapper_arguments(arguments: &[OsString]) -> Result<(OsString, Vec<OsString>), Error> {
    if arguments.len() < 3 {
        return Err(Error::Protocol("rustc-wrapper-arguments-missing".to_string()));
    }
    let compiler = arguments[1].clone();
    let compiler_arguments = arguments[2..].to_vec();
    assert!(!compiler_arguments.is_empty());
    Ok((compiler, compiler_arguments))
}

fn os_strings_to_strings(arguments: &[OsString]) -> Result<Vec<String>, Error> {
    arguments
        .iter()
        .map(|argument| {
            argument
                .to_str()
                .map(str::to_string)
                .ok_or_else(|| Error::Policy("rustc-wrapper-argument-not-utf8".to_string()))
        })
        .collect()
}

fn load_request_manifest(request: &WrapperRequest) -> Result<Option<WrapperInvocationManifest>, Error> {
    request
        .input
        .manifest_path
        .as_ref()
        .map(|path| load_json_file(Path::new(path), MAX_MANIFEST_BYTES, "daemon-manifest"))
        .transpose()
}

fn load_json_file<T: DeserializeOwned>(path: &Path, limit: u64, context: &str) -> Result<T, Error> {
    let bytes = read_file_bounded(path, limit, context)?;
    serde_json::from_slice(&bytes).map_err(|source| Error::Json {
        context: format!("decode-{context}"),
        source,
    })
}

/// Maximum number of symlink hops allowed when traversing a NixOS `environment.etc` policy chain.
const MAX_POLICY_SYMLINK_HOPS: u32 = 16;
/// Maximum number of path components allowed during trusted policy traversal.
const MAX_POLICY_PATH_COMPONENTS: usize = 64;
/// Hard upper bound on total traversal steps across all symlink hops.
const MAX_POLICY_TRAVERSAL_STEPS: usize = 256;
/// Maximum symlink target length accepted from `readlinkat`.
const MAX_POLICY_SYMLINK_TARGET_BYTES: usize = 4096;

/// Load a wrapper/daemon policy JSON file while preserving strict `O_NOFOLLOW` protection against
/// untrusted symlinks.
///
/// On NixOS, `environment.etc` installs `/etc/kiln/mantle-rust-cache-policy.json` (and sibling
/// `compile-slot-policy.json`) as a root-owned symlink chain
/// (`/etc/... -> /etc/static/... -> /nix/store/<hash>-...`). When the primary `O_NOFOLLOW` open
/// returns `ELOOP`, this helper walks the absolute path step-by-step from `/` via
/// `openat(O_NOFOLLOW | O_CLOEXEC)` + `fstat`/`fstatat(AT_SYMLINK_NOFOLLOW)`/`readlinkat`,
/// requiring:
/// - every ancestor directory is owned by `uid == 0`, not world-writable, and not group-writable
///   (except `/nix/store` itself when the sticky bit `0o1000` is set),
/// - every symlink hop (up to 16 hops) is owned by `uid == 0`,
/// - the final opened regular file fd resides strictly inside `/nix/store/<entry>` with `uid == 0`
///   and `(mode & 0o022) == 0`.
///
/// Relative paths, user-owned symlink parents, mid-chain user-owned symlinks, writable ancestors,
/// and non-`/nix/store/` targets all fail closed with `ELOOP`.
fn load_policy_json_file<T: DeserializeOwned>(path: &Path, limit: u64, context: &str) -> Result<T, Error> {
    let bytes = read_policy_file_bounded(path, limit, context)?;
    serde_json::from_slice(&bytes).map_err(|source| Error::Json {
        context: format!("decode-{context}"),
        source,
    })
}

fn read_policy_file_bounded(path: &Path, limit: u64, context: &str) -> Result<Vec<u8>, Error> {
    match read_file_bounded(path, limit, context) {
        Ok(bytes) => Ok(bytes),
        Err(Error::Io {
            context: io_context,
            source,
        }) if source.raw_os_error() == Some(libc::ELOOP) => {
            let file = open_trusted_nixos_store_policy_file(path, &io_context)?;
            read_opened_file_bounded(file, limit, context)
        }
        Err(other) => Err(other),
    }
}

fn policy_eloop_error(io_context: &str) -> Error {
    Error::Io {
        context: io_context.to_string(),
        source: std::io::Error::from_raw_os_error(libc::ELOOP),
    }
}

fn open_trusted_nixos_store_policy_file(path: &Path, io_context: &str) -> Result<fs::File, Error> {
    let mut pending = parse_initial_absolute_components(path).ok_or_else(|| policy_eloop_error(io_context))?;
    let mut dir_fd = open_verified_root_dir().ok_or_else(|| policy_eloop_error(io_context))?;
    let mut resolved_components: Vec<OsString> = Vec::new();
    let mut symlink_hops = 0_u32;

    for _step in 0..MAX_POLICY_TRAVERSAL_STEPS {
        let Some(component) = pending.pop_front() else {
            return Err(policy_eloop_error(io_context));
        };
        let c_name = CString::new(component.as_bytes()).map_err(|_| policy_eloop_error(io_context))?;
        let st = fstatat_nofollow(&dir_fd, &c_name).ok_or_else(|| policy_eloop_error(io_context))?;
        match st.st_mode & libc::S_IFMT {
            libc::S_IFLNK => {
                if st.st_uid != 0 {
                    return Err(policy_eloop_error(io_context));
                }
                symlink_hops = symlink_hops.checked_add(1).ok_or_else(|| policy_eloop_error(io_context))?;
                if symlink_hops > MAX_POLICY_SYMLINK_HOPS {
                    return Err(policy_eloop_error(io_context));
                }
                let target = readlinkat_bounded(&dir_fd, &c_name).ok_or_else(|| policy_eloop_error(io_context))?;
                pending = resolve_symlink_target_components(&resolved_components, &target, &pending)
                    .ok_or_else(|| policy_eloop_error(io_context))?;
                // Restart traversal from verified `/` so every ancestor of the symlink target is
                // re-verified with `openat(O_NOFOLLOW | O_DIRECTORY)` + `fstat`.
                dir_fd = open_verified_root_dir().ok_or_else(|| policy_eloop_error(io_context))?;
                resolved_components.clear();
            }
            libc::S_IFDIR => {
                if pending.is_empty() {
                    return Err(policy_eloop_error(io_context));
                }
                let child_fd = openat_nofollow(
                    &dir_fd,
                    &c_name,
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
                .ok_or_else(|| policy_eloop_error(io_context))?;
                let child_st = fstat_fd(&child_fd).ok_or_else(|| policy_eloop_error(io_context))?;
                if (child_st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
                    return Err(policy_eloop_error(io_context));
                }
                let next_path = build_absolute_path(&resolved_components, &component);
                if !is_trusted_policy_ancestor_dir(&next_path, child_st.st_uid, child_st.st_mode) {
                    return Err(policy_eloop_error(io_context));
                }
                dir_fd = child_fd;
                resolved_components.push(component);
            }
            libc::S_IFREG => {
                if !pending.is_empty() {
                    return Err(policy_eloop_error(io_context));
                }
                let final_path = build_absolute_path(&resolved_components, &component);
                let file_fd = openat_nofollow(&dir_fd, &c_name, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .ok_or_else(|| policy_eloop_error(io_context))?;
                let file_st = fstat_fd(&file_fd).ok_or_else(|| policy_eloop_error(io_context))?;
                if !is_trusted_policy_regular_file(&final_path, file_st.st_uid, file_st.st_mode) {
                    return Err(policy_eloop_error(io_context));
                }
                return Ok(fs::File::from(file_fd));
            }
            _ => return Err(policy_eloop_error(io_context)),
        }
    }

    Err(policy_eloop_error(io_context))
}

fn open_verified_root_dir() -> Option<OwnedFd> {
    // SAFETY: `c"/"` is a valid static NUL-terminated path and flags open a read-only directory fd.
    let raw = unsafe { libc::open(c"/".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if raw < 0 {
        return None;
    }
    // SAFETY: `raw` is a newly opened owned file descriptor returned by `libc::open`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let st = fstat_fd(&fd)?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return None;
    }
    if !is_trusted_policy_ancestor_dir(Path::new("/"), st.st_uid, st.st_mode) {
        return None;
    }
    Some(fd)
}

fn openat_nofollow(dir_fd: &OwnedFd, c_name: &CString, flags: libc::c_int) -> Option<OwnedFd> {
    // SAFETY: `dir_fd` is a valid open directory descriptor and `c_name` is NUL-terminated.
    let raw = unsafe { libc::openat(dir_fd.as_raw_fd(), c_name.as_ptr(), flags) };
    if raw < 0 {
        return None;
    }
    // SAFETY: `raw` is a newly opened owned file descriptor returned by `libc::openat`.
    Some(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn fstat_fd(fd: &OwnedFd) -> Option<libc::stat> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `fd` is a valid open file descriptor and `stat` is writable storage for `libc::stat`.
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `libc::fstat` succeeded and initialized `stat`.
    Some(unsafe { stat.assume_init() })
}

fn fstatat_nofollow(dir_fd: &OwnedFd, c_name: &CString) -> Option<libc::stat> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `dir_fd` is a valid open directory fd, `c_name` is NUL-terminated, and `stat` is valid.
    let rc =
        unsafe { libc::fstatat(dir_fd.as_raw_fd(), c_name.as_ptr(), stat.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `libc::fstatat` succeeded and initialized `stat`.
    Some(unsafe { stat.assume_init() })
}

fn readlinkat_bounded(dir_fd: &OwnedFd, c_name: &CString) -> Option<OsString> {
    let mut buf = [0_u8; MAX_POLICY_SYMLINK_TARGET_BYTES];
    // SAFETY: `dir_fd` is a valid open directory fd, `c_name` is NUL-terminated, and `buf` is valid.
    let n = unsafe {
        libc::readlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), buf.as_mut_ptr().cast::<libc::c_char>(), buf.len())
    };
    if n <= 0 {
        return None;
    }
    let len = usize::try_from(n).ok()?;
    if len >= buf.len() {
        return None;
    }
    let bytes = &buf[..len];
    if bytes.iter().any(|&b| b < 0x20 || b == 0x7F) {
        return None;
    }
    Some(OsStr::from_bytes(bytes).to_os_string())
}

fn parse_initial_absolute_components(path: &Path) -> Option<VecDeque<OsString>> {
    if !path.is_absolute() {
        return None;
    }
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return None;
    }
    let mut out = VecDeque::new();
    for component in components {
        match component {
            Component::Normal(segment) => {
                let bytes = segment.as_bytes();
                if bytes.is_empty() || bytes.iter().any(|&b| b < 0x20 || b == 0x7F || b == b'/') {
                    return None;
                }
                out.push_back(segment.to_os_string());
                if out.len() > MAX_POLICY_PATH_COMPONENTS {
                    return None;
                }
            }
            _ => return None,
        }
    }
    if out.is_empty() {
        return None;
    }
    Some(out)
}

fn resolve_symlink_target_components(
    resolved_parent: &[OsString],
    target: &OsStr,
    remaining_pending: &VecDeque<OsString>,
) -> Option<VecDeque<OsString>> {
    let target_bytes = target.as_bytes();
    if target_bytes.is_empty() || target_bytes.iter().any(|&b| b < 0x20 || b == 0x7F) {
        return None;
    }
    let mut next: Vec<OsString> = if target_bytes.first() == Some(&b'/') {
        Vec::new()
    } else {
        resolved_parent.to_vec()
    };
    let mut saw_root = false;
    for component in Path::new(target).components() {
        match component {
            Component::RootDir if !saw_root && next.is_empty() => {
                saw_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                next.pop()?;
            }
            Component::Normal(segment) => {
                let seg_bytes = segment.as_bytes();
                if seg_bytes.is_empty() || seg_bytes.iter().any(|&b| b < 0x20 || b == 0x7F || b == b'/') {
                    return None;
                }
                next.push(segment.to_os_string());
            }
            _ => return None,
        }
        if next.len() > MAX_POLICY_PATH_COMPONENTS {
            return None;
        }
    }
    for tail in remaining_pending {
        next.push(tail.clone());
        if next.len() > MAX_POLICY_PATH_COMPONENTS {
            return None;
        }
    }
    if next.is_empty() {
        return None;
    }
    Some(VecDeque::from(next))
}

fn build_absolute_path(resolved: &[OsString], next: &OsString) -> PathBuf {
    let mut path = PathBuf::from("/");
    for part in resolved {
        path.push(part);
    }
    path.push(next);
    path
}

fn is_trusted_policy_ancestor_dir(path: &Path, uid: u32, mode: u32) -> bool {
    if uid != 0 || (mode & 0o002) != 0 {
        return false;
    }
    if (mode & 0o020) == 0 {
        return true;
    }
    // NixOS/OnixOS mount `/nix/store` and `/mantle/store` as `0o1775` (group-writable with sticky bit).
    (path == Path::new("/nix/store") || path == Path::new(STORE_PREFIX)) && (mode & 0o1000) != 0
}

fn is_trusted_policy_regular_file(path: &Path, uid: u32, mode: u32) -> bool {
    (mode & libc::S_IFMT) == libc::S_IFREG
        && uid == 0
        && (mode & 0o022) == 0
        && is_allowed_nixos_store_policy_target(path, 0)
}

fn is_allowed_nixos_store_policy_target(canonical: &Path, symlink_uid: u32) -> bool {
    if symlink_uid != 0 {
        return false;
    }
    let Some(text) = canonical.to_str() else {
        return false;
    };
    let bytes = text.as_bytes();
    if bytes.iter().any(|&b| b < 0x20 || b == 0x7F) || bytes.windows(2).any(|w| w == b"..") {
        return false;
    }
    bytes
        .strip_prefix(b"/nix/store/")
        .or_else(|| bytes.strip_prefix(b"/mantle/store/"))
        .and_then(|rest| rest.first().copied())
        .is_some_and(|first| first != b'/' && first != b'.')
}

fn read_file_bounded(path: &Path, limit: u64, context: &str) -> Result<Vec<u8>, Error> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path).map_err(
        |source| Error::Io {
            context: format!("open-{context}"),
            source,
        },
    )?;
    read_opened_file_bounded(file, limit, context)
}

fn read_opened_file_bounded(mut file: fs::File, limit: u64, context: &str) -> Result<Vec<u8>, Error> {
    let metadata = file.metadata().map_err(|source| Error::Io {
        context: format!("stat-{context}"),
        source,
    })?;
    if !metadata.file_type().is_file() || metadata.len() > limit {
        return Err(Error::Bound(format!("{context}-invalid-or-too-large")));
    }
    let capacity_bytes =
        usize::try_from(metadata.len()).map_err(|_| Error::Bound(format!("{context}-size-unrepresentable")))?;
    let mut bytes = vec![0_u8; capacity_bytes];
    file.read_exact(&mut bytes).map_err(|source| Error::Io {
        context: format!("read-{context}"),
        source,
    })?;
    let mut extra = [0_u8; 1];
    let extra_count_bytes = file.read(&mut extra).map_err(|source| Error::Io {
        context: format!("check-eof-{context}"),
        source,
    })?;
    if extra_count_bytes != 0 {
        return Err(Error::Bound(format!("{context}-changed-during-read")));
    }
    assert_eq!(bytes.len(), capacity_bytes);
    assert_eq!(extra_count_bytes, 0);
    Ok(bytes)
}

fn hash_directory_bounded(root: &Path, limit_bytes: u64) -> Result<String, Error> {
    let max_entries = usize::try_from(crunch_rust_cache_core::MAX_TREE_ENTRIES)
        .map_err(|_| Error::Bound("rustc-wrapper-directory-entry-limit-unrepresentable".to_string()))?;
    let mut scan = DirectoryScan {
        root,
        limit_bytes,
        total_bytes: 0,
        max_entries,
        facts: Vec::with_capacity(max_entries),
        pending: Vec::with_capacity(max_entries),
    };
    scan.pending.push(PendingDirectory {
        path: root.to_path_buf(),
        depth: 0,
    });
    for _ in 0..max_entries {
        let Some(directory) = scan.pending.pop() else {
            break;
        };
        scan_one_directory(&mut scan, directory)?;
    }
    if !scan.pending.is_empty() {
        return Err(Error::Bound("rustc-wrapper-directory-entry-limit-exceeded".to_string()));
    }
    scan.facts.sort();
    if scan.facts.windows(2).any(|pair| pair[0].relative_path == pair[1].relative_path) {
        return Err(Error::Policy("rustc-wrapper-directory-entry-duplicate".to_string()));
    }
    let digest = directory_identity_from_facts(&scan.facts)?;
    assert!(scan.facts.len() <= max_entries);
    assert!(scan.total_bytes <= limit_bytes);
    Ok(digest)
}

struct DirectoryScan<'a> {
    root: &'a Path,
    limit_bytes: u64,
    total_bytes: u64,
    max_entries: usize,
    facts: Vec<DirectoryEntryFact>,
    pending: Vec<PendingDirectory>,
}

fn scan_one_directory(scan: &mut DirectoryScan<'_>, directory: PendingDirectory) -> Result<(), Error> {
    if directory.depth > crunch_rust_cache_core::MAX_TREE_DEPTH {
        return Err(Error::Bound("rustc-wrapper-directory-depth-limit-exceeded".to_string()));
    }
    let remaining_entries = scan
        .max_entries
        .checked_sub(scan.facts.len())
        .ok_or_else(|| Error::Bound("rustc-wrapper-directory-entry-count-underflow".to_string()))?;
    let entries = read_directory_entries(&directory.path, remaining_entries)?;
    for entry in entries {
        let fact = scan_directory_entry(scan, &directory, entry.path())?;
        scan.facts.push(fact);
    }
    assert!(scan.facts.len() <= scan.max_entries);
    assert!(scan.total_bytes <= scan.limit_bytes);
    Ok(())
}

fn read_directory_entries(path: &Path, remaining_entries: usize) -> Result<Vec<fs::DirEntry>, Error> {
    assert!(!path.as_os_str().is_empty());
    let scan_entries = remaining_entries
        .checked_add(1)
        .ok_or_else(|| Error::Bound("rustc-wrapper-directory-scan-count-overflow".to_string()))?;
    let read_dir = fs::read_dir(path).map_err(|source| Error::Io {
        context: "read-declared-directory".to_string(),
        source,
    })?;
    let mut entries = Vec::with_capacity(scan_entries);
    for entry in read_dir.take(scan_entries) {
        entries.push(entry.map_err(|source| Error::Io {
            context: "read-declared-directory-entry".to_string(),
            source,
        })?);
    }
    if entries.len() > remaining_entries {
        return Err(Error::Bound("rustc-wrapper-directory-entry-limit-exceeded".to_string()));
    }
    entries.sort_by(|left, right| left.file_name().as_bytes().cmp(right.file_name().as_bytes()));
    assert!(entries.len() <= remaining_entries);
    assert!(path.is_dir());
    Ok(entries)
}

fn scan_directory_entry(
    scan: &mut DirectoryScan<'_>,
    directory: &PendingDirectory,
    path: PathBuf,
) -> Result<DirectoryEntryFact, Error> {
    let metadata = fs::symlink_metadata(&path).map_err(|source| Error::Io {
        context: "stat-declared-directory-entry".to_string(),
        source,
    })?;
    let relative_path = path
        .strip_prefix(scan.root)
        .map_err(|_| Error::Policy("rustc-wrapper-directory-entry-outside-root".to_string()))?
        .as_os_str()
        .as_bytes()
        .to_vec();
    let mode = metadata.permissions().mode() & 0o7777;
    let (kind, size_bytes, content_identity) = classify_directory_entry(scan, directory, &path, &metadata)?;
    assert!(!relative_path.is_empty());
    assert!(scan.total_bytes <= scan.limit_bytes);
    Ok(DirectoryEntryFact {
        relative_path,
        kind,
        mode,
        size_bytes,
        content_identity,
    })
}

fn classify_directory_entry(
    scan: &mut DirectoryScan<'_>,
    directory: &PendingDirectory,
    path: &Path,
    metadata: &fs::Metadata,
) -> Result<(DirectoryEntryKind, u64, Vec<u8>), Error> {
    assert!(!path.as_os_str().is_empty());
    assert!(scan.total_bytes <= scan.limit_bytes);
    if metadata.file_type().is_dir() {
        let depth = directory
            .depth
            .checked_add(1)
            .ok_or_else(|| Error::Bound("rustc-wrapper-directory-depth-overflow".to_string()))?;
        scan.pending.push(PendingDirectory {
            path: path.to_path_buf(),
            depth,
        });
        return Ok((DirectoryEntryKind::Directory, 0, Vec::new()));
    }
    if metadata.file_type().is_file() {
        add_directory_bytes(scan, metadata.len())?;
        let digest = hash_file_bounded(path, scan.limit_bytes)?;
        return Ok((DirectoryEntryKind::File, metadata.len(), digest.into_bytes()));
    }
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(path).map_err(|source| Error::Io {
            context: "read-declared-directory-symlink".to_string(),
            source,
        })?;
        if !symlink_target_stays_within_root(scan.root, path, &target) {
            return Err(Error::Policy("rustc-wrapper-directory-symlink-escape".to_string()));
        }
        let target = target.as_os_str().as_bytes().to_vec();
        let size_bytes = u64::try_from(target.len())
            .map_err(|_| Error::Bound("rustc-wrapper-symlink-size-unrepresentable".to_string()))?;
        add_directory_bytes(scan, size_bytes)?;
        return Ok((DirectoryEntryKind::Symlink, size_bytes, target));
    }
    Err(Error::Policy("rustc-wrapper-directory-entry-kind-unsupported".to_string()))
}

fn symlink_target_stays_within_root(root: &Path, link: &Path, target: &Path) -> bool {
    assert!(!root.as_os_str().is_empty());
    assert!(!link.as_os_str().is_empty());
    let Some(parent) = link.parent() else {
        return false;
    };
    let Ok(relative_parent) = parent.strip_prefix(root) else {
        return false;
    };
    let mut depth = relative_parent.components().filter(|component| matches!(component, Component::Normal(_))).count();
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => {
                let Some(next_depth) = depth.checked_add(1) else {
                    return false;
                };
                depth = next_depth;
            }
            Component::ParentDir => {
                let Some(next_depth) = depth.checked_sub(1) else {
                    return false;
                };
                depth = next_depth;
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

fn add_directory_bytes(scan: &mut DirectoryScan<'_>, size_bytes: u64) -> Result<(), Error> {
    scan.total_bytes = scan
        .total_bytes
        .checked_add(size_bytes)
        .ok_or_else(|| Error::Bound("rustc-wrapper-directory-bytes-overflow".to_string()))?;
    if scan.total_bytes > scan.limit_bytes {
        return Err(Error::Bound("rustc-wrapper-directory-bytes-limit-exceeded".to_string()));
    }
    assert!(scan.total_bytes >= size_bytes);
    assert!(scan.total_bytes <= scan.limit_bytes);
    Ok(())
}

fn directory_identity_from_facts(facts: &[DirectoryEntryFact]) -> Result<String, Error> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(DIRECTORY_IDENTITY_DOMAIN);
    hasher.update(&[DIRECTORY_IDENTITY_SEPARATOR]);
    for fact in facts {
        update_hash_bytes(&mut hasher, &fact.relative_path)?;
        let kind = match fact.kind {
            DirectoryEntryKind::Directory => 0_u8,
            DirectoryEntryKind::File => 1_u8,
            DirectoryEntryKind::Symlink => 2_u8,
        };
        hasher.update(&[kind]);
        hasher.update(&fact.mode.to_be_bytes());
        hasher.update(&fact.size_bytes.to_be_bytes());
        update_hash_bytes(&mut hasher, &fact.content_identity)?;
    }
    let digest = hasher.finalize().to_hex().to_string();
    assert_eq!(digest.len(), crunch_rust_cache_core::BLAKE3_HEX_CHARS);
    assert!(facts.windows(2).all(|pair| pair[0] < pair[1]));
    Ok(digest)
}

fn update_hash_bytes(hasher: &mut blake3::Hasher, bytes: &[u8]) -> Result<(), Error> {
    let length_bytes = u64::try_from(bytes.len())
        .map_err(|_| Error::Bound("rustc-wrapper-directory-field-size-unrepresentable".to_string()))?;
    hasher.update(&length_bytes.to_be_bytes());
    hasher.update(bytes);
    assert_eq!(u64::try_from(bytes.len()).ok(), Some(length_bytes));
    Ok(())
}

fn hash_file_bounded(path: &Path, limit: u64) -> Result<String, Error> {
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path).map_err(
        |source| Error::Io {
            context: "open-hash-input".to_string(),
            source,
        },
    )?;
    let mut hasher = blake3::Hasher::new();
    let mut total_bytes = 0_u64;
    let mut buffer = [0_u8; READ_BUFFER_BYTES];
    let read_buffer_bytes = u64::try_from(READ_BUFFER_BYTES)
        .map_err(|_| Error::Bound("rustc-wrapper-hash-buffer-size-unrepresentable".to_string()))?;
    let iteration_count_max = limit
        .checked_div(read_buffer_bytes)
        .and_then(|count| count.checked_add(EXTRA_EOF_READ_ITERATIONS))
        .ok_or_else(|| Error::Bound("rustc-wrapper-hash-iteration-count-overflow".to_string()))?;
    for _ in 0..iteration_count_max {
        let count = file.read(&mut buffer).map_err(|source| Error::Io {
            context: "read-hash-input".to_string(),
            source,
        })?;
        if count == 0 {
            break;
        }
        total_bytes = total_bytes
            .checked_add(
                u64::try_from(count).map_err(|_| Error::Bound("rustc-wrapper-hash-count-invalid".to_string()))?,
            )
            .ok_or_else(|| Error::Bound("rustc-wrapper-hash-bytes-overflow".to_string()))?;
        if total_bytes > limit {
            return Err(Error::Bound("rustc-wrapper-hash-input-too-large".to_string()));
        }
        hasher.update(&buffer[..count]);
    }
    assert!(total_bytes <= limit);
    assert!(iteration_count_max >= EXTRA_EOF_READ_ITERATIONS);
    Ok(hasher.finalize().to_hex().to_string())
}

fn hash_procmacro_or_file_bounded(path: &Path, limit: u64) -> Result<String, Error> {
    if path.extension().and_then(OsStr::to_str) == Some("so") {
        let identity = procmacro_stream::compute_procmacro_file_id(
            path,
            &crunch_rust_cache_core::procmacro_id::ElfDylibIdPolicy::default(),
            limit,
        )
        .map_err(|error| match error {
            procmacro_stream::ProcMacroStreamError::FileTooLarge { .. }
            | procmacro_stream::ProcMacroStreamError::ZeroMaxBytes => Error::Bound(error.to_string()),
            procmacro_stream::ProcMacroStreamError::Io { context, source } => Error::Io {
                context: context.to_string(),
                source,
            },
            other => Error::Policy(other.to_string()),
        })?;
        return Ok(identity.digest_hex);
    }
    hash_file_bounded(path, limit)
}

pub fn write_frame<T: Serialize>(writer: &mut impl Write, value: &T, limit: u64) -> Result<(), Error> {
    let bytes = serde_json::to_vec(value).map_err(|source| Error::Json {
        context: "encode-protocol-frame".to_string(),
        source,
    })?;
    let length_bytes =
        u64::try_from(bytes.len()).map_err(|_| Error::Bound("rustc-wrapper-frame-size-invalid".to_string()))?;
    if length_bytes == 0 || length_bytes > limit {
        return Err(Error::Bound("rustc-wrapper-frame-size-invalid".to_string()));
    }
    writer.write_all(&length_bytes.to_be_bytes()).map_err(|source| Error::Io {
        context: "write-protocol-frame-prefix".to_string(),
        source,
    })?;
    writer.write_all(&bytes).map_err(|source| Error::Io {
        context: "write-protocol-frame-body".to_string(),
        source,
    })?;
    assert!(length_bytes > 0);
    assert!(length_bytes <= limit);
    Ok(())
}

pub fn read_frame<T: DeserializeOwned>(reader: &mut impl Read, limit: u64) -> Result<T, Error> {
    let mut prefix = [0_u8; FRAME_PREFIX_BYTES];
    reader.read_exact(&mut prefix).map_err(|source| Error::Io {
        context: "read-protocol-frame-prefix".to_string(),
        source,
    })?;
    let length_bytes = u64::from_be_bytes(prefix);
    if length_bytes == 0 || length_bytes > limit {
        return Err(Error::Bound("rustc-wrapper-frame-size-invalid".to_string()));
    }
    let frame_size_bytes =
        usize::try_from(length_bytes).map_err(|_| Error::Bound("rustc-wrapper-frame-size-invalid".to_string()))?;
    let mut bytes = vec![0_u8; frame_size_bytes];
    reader.read_exact(&mut bytes).map_err(|source| Error::Io {
        context: "read-protocol-frame-body".to_string(),
        source,
    })?;
    let value = serde_json::from_slice(&bytes).map_err(|source| Error::Json {
        context: "decode-protocol-frame".to_string(),
        source,
    })?;
    assert!(length_bytes > 0);
    assert_eq!(bytes.len(), frame_size_bytes);
    Ok(value)
}

fn publish_immutable_bytes(directory: &Path, destination: &Path, bytes: &[u8], context: &str) -> Result<(), Error> {
    assert!(destination.starts_with(directory));
    assert!(!bytes.is_empty());
    let mut temporary =
        Builder::new()
            .prefix(".mantle-rustc-")
            .suffix(TEMP_SUFFIX)
            .tempfile_in(directory)
            .map_err(|source| Error::Io {
                context: format!("create-{context}-stage"),
                source,
            })?;
    temporary.as_file_mut().write_all(bytes).map_err(|source| Error::Io {
        context: format!("write-{context}-stage"),
        source,
    })?;
    temporary.as_file_mut().sync_all().map_err(|source| Error::Io {
        context: format!("sync-{context}-stage"),
        source,
    })?;
    temporary.persist_noclobber(destination).map_err(|error| Error::Io {
        context: format!("publish-{context}"),
        source: error.error,
    })?;
    assert!(destination.is_file());
    Ok(())
}

fn persist_receipt(directory: &Path, receipt: WrapperReceipt) -> Result<WrapperReceipt, Error> {
    assert!(!directory.as_os_str().is_empty());
    assert!(!receipt.receipt_ref.is_empty());
    create_private_directory(directory)?;
    let digest = receipt
        .receipt_ref
        .rsplit('/')
        .next()
        .ok_or_else(|| Error::Protocol("rustc-wrapper-receipt-digest-missing".to_string()))?;
    let destination = directory.join(format!("{digest}{RECEIPT_SUFFIX}"));
    let bytes = serde_json::to_vec_pretty(&receipt).map_err(|source| Error::Json {
        context: "encode-wrapper-receipt".to_string(),
        source,
    })?;
    if destination.exists() {
        let existing = read_file_bounded(
            &destination,
            crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            "existing-wrapper-receipt",
        )?;
        let existing_receipt = serde_json::from_slice::<WrapperReceipt>(&existing).map_err(|source| Error::Json {
            context: "decode-existing-wrapper-receipt".to_string(),
            source,
        })?;
        if existing_receipt != receipt {
            return Err(Error::Protocol("rustc-wrapper-receipt-collision".to_string()));
        }
        return Ok(receipt);
    }
    let mut temporary =
        Builder::new().prefix(".mantle-rustc-receipt-").suffix(TEMP_SUFFIX).tempfile_in(directory).map_err(
            |source| Error::Io {
                context: "create-wrapper-receipt-stage".to_string(),
                source,
            },
        )?;
    temporary.as_file_mut().write_all(&bytes).map_err(|source| Error::Io {
        context: "write-wrapper-receipt-stage".to_string(),
        source,
    })?;
    temporary.as_file_mut().sync_all().map_err(|source| Error::Io {
        context: "sync-wrapper-receipt-stage".to_string(),
        source,
    })?;
    temporary.persist_noclobber(&destination).map_err(|error| Error::Io {
        context: "publish-wrapper-receipt".to_string(),
        source: error.error,
    })?;
    assert!(destination.is_file());
    Ok(receipt)
}

fn enqueue_async_shared_result(
    context: &DaemonContext,
    result: &crunch_rust_cache_core::RustUnitResult,
) -> Result<(), Error> {
    let queue = context
        .async_shared_queue
        .as_ref()
        .ok_or_else(|| Error::Policy("rustc-wrapper-async-shared-queue-missing".to_string()))?;
    let payload = serde_json::to_vec(result).map_err(|source| Error::Json {
        context: "encode-async-shared-result".to_string(),
        source,
    })?;
    let key = format!("o/shared-result/{}", result.result_ref);
    queue
        .enqueue_put(key, payload, Mutability::Immutable)
        .map_err(|error| Error::Process(format!("async-shared-enqueue:{error}")))?;
    Ok(())
}

fn publish_shared_result(
    context: &DaemonContext,
    result: &crunch_rust_cache_core::RustUnitResult,
) -> Result<(), Error> {
    let target = SharedPublishTarget {
        cache: context.cache.clone(),
        policy_id: context.policy.policy_id.clone(),
        publication: context.policy.publication.clone(),
        shared_policy: context.shared_policy.clone(),
        quorum_policy: context.quorum_policy.clone(),
        sources: context.sources.clone(),
    };
    publish_shared_result_with_target(&target, result)
}

fn publish_shared_result_with_target(
    target: &SharedPublishTarget,
    result: &crunch_rust_cache_core::RustUnitResult,
) -> Result<(), Error> {
    if let Some(quorum_policy) = &target.quorum_policy {
        let decision = quorum_cli::check_quorum_promotion_gate(&target.cache, &result.input.action_ref, quorum_policy)?;
        if !decision.promoted || decision.receipt.is_none() {
            return Err(Error::Policy("rustc-wrapper-quorum-promotion-required".to_string()));
        }
    }
    let publication = &target.publication;
    let source_id = publication
        .source_id
        .as_ref()
        .ok_or_else(|| Error::Policy("rustc-wrapper-publication-source-missing".to_string()))?;
    let source = target
        .sources
        .iter()
        .find(|source| source.source_id() == source_id)
        .ok_or_else(|| Error::Policy("rustc-wrapper-publication-source-unknown".to_string()))?;
    let signer_name = publication
        .signer_name
        .as_ref()
        .ok_or_else(|| Error::Policy("rustc-wrapper-publication-signer-missing".to_string()))?;
    let credentials_dir = read_credentials_directory_env()?;
    let signing_key =
        load_signing_key_with_credentials_dir(publication.signing_key_path.as_deref(), credentials_dir.as_deref())?;
    let publication_outcome = target
        .cache
        .publish_shared_blocking(source.as_ref(), SharedPublishRequest {
            result,
            producer: RustResultProducerIdentity {
                producer_id: "mantle-rust-cache-daemon".to_string(),
                producer_policy_id: target.policy_id.clone(),
            },
            signer_name: signer_name.clone(),
            signing_key: &signing_key,
            policy: &target.shared_policy,
        })
        .map_err(|error| Error::Process(format!("shared-cache-publish:{error}")))?;
    assert!(target.shared_policy.publishes_enabled);
    assert_eq!(publication_outcome.result_ref, result.result_ref);
    Ok(())
}

fn read_credentials_directory_env() -> Result<Option<String>, Error> {
    match std::env::var(SYSTEMD_CREDENTIALS_DIRECTORY_ENV) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(Error::Policy("rustc-wrapper-credentials-directory-invalid".to_string()))
        }
    }
}

fn validate_credential_dir(raw: &str) -> Result<Option<PathBuf>, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | b'\0')) {
        return Err(Error::Policy("rustc-wrapper-credentials-directory-invalid".to_string()));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() || path.components().any(|component| matches!(component, Component::ParentDir)) {
        return Err(Error::Policy("rustc-wrapper-credentials-directory-invalid".to_string()));
    }
    assert!(path.is_absolute());
    Ok(Some(path.to_path_buf()))
}

fn validate_signing_key_path(raw: &str) -> Result<PathBuf, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | b'\0')) {
        return Err(Error::Policy("rustc-wrapper-publication-key-path-invalid".to_string()));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() || path.components().any(|component| matches!(component, Component::ParentDir)) {
        return Err(Error::Policy("rustc-wrapper-publication-key-path-invalid".to_string()));
    }
    assert!(path.is_absolute());
    Ok(path.to_path_buf())
}

fn resolve_signing_key_path(
    policy_path: Option<&str>,
    credentials_dir: Option<&str>,
) -> Result<Option<PathBuf>, Error> {
    if let Some(dir_raw) = credentials_dir
        && let Some(dir_path) = validate_credential_dir(dir_raw)?
    {
        match fs::symlink_metadata(&dir_path) {
            Ok(dir_meta) => {
                if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
                    return Err(Error::Policy("rustc-wrapper-credentials-directory-invalid".to_string()));
                }
                let credential_path = dir_path.join(IROH_SECRET_KEY_CREDENTIAL_NAME);
                match fs::symlink_metadata(&credential_path) {
                    Ok(metadata) => {
                        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                            return Err(Error::Policy(
                                "rustc-wrapper-signing-key-credential-not-regular-file".to_string(),
                            ));
                        }
                        return Ok(Some(credential_path));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(Error::Io {
                            context: "stat-signing-key-credential".to_string(),
                            source,
                        });
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(Error::Io {
                    context: "stat-credentials-directory".to_string(),
                    source,
                });
            }
        }
    }
    match policy_path {
        Some(raw) => Ok(Some(validate_signing_key_path(raw)?)),
        None => Ok(None),
    }
}

fn load_signing_key_with_credentials_dir(
    policy_path: Option<&str>,
    credentials_dir: Option<&str>,
) -> Result<SigningKey, Error> {
    let key_path = resolve_signing_key_path(policy_path, credentials_dir)?
        .ok_or_else(|| Error::Policy("rustc-wrapper-publication-key-missing".to_string()))?;
    load_signing_key(&key_path)
}

fn load_signing_key(path: &Path) -> Result<SigningKey, Error> {
    // Allow up to 2 trailing newline bytes (\r\n or \n) on 64-char hex seed files
    // such as `/var/lib/kiln-mantle/cas/iroh-secret.key`.
    const MAX_HEX_KEY_TRAILING_BYTES: usize = 2;
    let key_limit_bytes = u64::try_from(SIGNING_KEY_HEX_BYTES.saturating_add(MAX_HEX_KEY_TRAILING_BYTES))
        .map_err(|_| Error::Bound("rustc-wrapper-signing-key-limit-unrepresentable".to_string()))?;
    let bytes = read_file_bounded(path, key_limit_bytes, "rust-cache-signing-key")?;
    let key_bytes = if bytes.len() == SIGNING_KEY_BYTES {
        bytes
    } else {
        let trimmed = bytes.strip_suffix(b"\r\n").or_else(|| bytes.strip_suffix(b"\n")).unwrap_or(&bytes);
        if trimmed.len() == SIGNING_KEY_HEX_BYTES {
            decode_hex(trimmed)?
        } else {
            return Err(Error::Policy("rustc-wrapper-signing-key-size-invalid".to_string()));
        }
    };
    let key: [u8; SIGNING_KEY_BYTES] = key_bytes
        .try_into()
        .map_err(|_| Error::Policy("rustc-wrapper-signing-key-size-invalid".to_string()))?;
    Ok(SigningKey::from_bytes(&key))
}

const HEX_PAIR_BYTES: usize = 2;

fn decode_hex(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    if !bytes.len().is_multiple_of(HEX_PAIR_BYTES) {
        return Err(Error::Policy("rustc-wrapper-signing-key-hex-invalid".to_string()));
    }
    let mut output = Vec::with_capacity(bytes.len() / HEX_PAIR_BYTES);
    let (pairs, remainder) = bytes.as_chunks::<HEX_PAIR_BYTES>();
    debug_assert!(remainder.is_empty());
    for [high_byte, low_byte] in pairs {
        let high = hex_value(*high_byte)?;
        let low = hex_value(*low_byte)?;
        output.push((high << 4) | low);
    }
    assert_eq!(output.len().checked_mul(HEX_PAIR_BYTES), Some(bytes.len()));
    Ok(output)
}

fn hex_value(byte: u8) -> Result<u8, Error> {
    match byte {
        b'0'..=b'9' => byte
            .checked_sub(b'0')
            .ok_or_else(|| Error::Policy("rustc-wrapper-signing-key-hex-invalid".to_string())),
        b'a'..=b'f' => byte
            .checked_sub(b'a')
            .and_then(|value| value.checked_add(10))
            .ok_or_else(|| Error::Policy("rustc-wrapper-signing-key-hex-invalid".to_string())),
        _ => Err(Error::Policy("rustc-wrapper-signing-key-hex-invalid".to_string())),
    }
}

fn open_result_sources(policy: &WrapperDaemonPolicy) -> Result<Vec<Arc<dyn RustResultSource>>, Error> {
    assert!(policy.result_sources.len() <= crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESULT_SOURCES);
    let mut sources = Vec::<Arc<dyn RustResultSource>>::with_capacity(policy.result_sources.len());
    for configured in &policy.result_sources {
        let source: Arc<dyn RustResultSource> = match configured.kind {
            crunch_rust_cache_core::wrapper::WrapperResultSourceKind::Directory => Arc::new(
                DirectoryRustResultSource::open(PathBuf::from(&configured.endpoint), false)
                    .map_err(|error| Error::Process(format!("open-directory-result-source:{error}")))?,
            ),
            crunch_rust_cache_core::wrapper::WrapperResultSourceKind::Http => Arc::new(
                HttpRustResultSource::new(&configured.endpoint, Duration::from_millis(policy.limits.elapsed_millis))
                    .map_err(|error| Error::Process(format!("open-http-result-source:{error}")))?,
            ),
            crunch_rust_cache_core::wrapper::WrapperResultSourceKind::IrohMesh => {
                Arc::new(iroh_mesh_cache::IrohMeshRustResultSource::open_from_endpoint_uri(
                    &configured.endpoint,
                    Duration::from_millis(policy.limits.elapsed_millis),
                )?)
            }
        };
        if source.source_id() != configured.source_id {
            return Err(Error::Policy("rustc-wrapper-result-source-id-mismatch".to_string()));
        }
        sources.push(source);
    }
    assert_eq!(sources.len(), policy.result_sources.len());
    assert!(sources.len() <= crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESULT_SOURCES);
    Ok(sources)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingSocketProbe {
    Active,
    Stale,
    Gone,
    Indeterminate,
}

fn classify_existing_socket_probe(result: &std::io::Result<UnixStream>) -> ExistingSocketProbe {
    match result {
        Ok(_) => ExistingSocketProbe::Active,
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => ExistingSocketProbe::Stale,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ExistingSocketProbe::Gone,
        Err(_) => ExistingSocketProbe::Indeterminate,
    }
}

fn prepare_socket(socket: &str) -> Result<(), Error> {
    assert!(!socket.is_empty());
    let path = Path::new(socket);
    let parent = path.parent().ok_or_else(|| Error::Policy("rustc-wrapper-socket-parent-missing".to_string()))?;
    create_private_directory(parent)?;
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if !metadata.file_type().is_socket() {
            return Err(Error::Policy("rustc-wrapper-socket-path-occupied".to_string()));
        }
        let probe = UnixStream::connect(path);
        match classify_existing_socket_probe(&probe) {
            ExistingSocketProbe::Active => {
                return Err(Error::Policy("rustc-wrapper-socket-already-active".to_string()));
            }
            ExistingSocketProbe::Stale => {
                fs::remove_file(path).map_err(|source| Error::Io {
                    context: "remove-stale-daemon-socket".to_string(),
                    source,
                })?;
            }
            ExistingSocketProbe::Gone => {}
            ExistingSocketProbe::Indeterminate => {
                return Err(Error::Policy("rustc-wrapper-socket-probe-failed".to_string()));
            }
        }
    }
    assert!(!path.exists());
    Ok(())
}

fn remove_socket(socket: &str) {
    let path = Path::new(socket);
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            if let Err(error) = fs::remove_file(path) {
                eprintln!("mantle-rust-cache-daemon:remove-socket:{error}");
            }
        }
        Ok(_) | Err(_) => {}
    }
}

fn create_private_directory(path: &Path) -> Result<(), Error> {
    fs::create_dir_all(path).map_err(|source| Error::Io {
        context: "create-private-directory".to_string(),
        source,
    })?;
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: "stat-private-directory".to_string(),
        source,
    })?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(Error::Policy("rustc-wrapper-private-directory-invalid".to_string()));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_DIRECTORY_MODE)).map_err(|source| Error::Io {
        context: "chmod-private-directory".to_string(),
        source,
    })?;
    assert!(path.is_dir());
    Ok(())
}

fn remove_tree_if_exists(path: &Path) -> Result<(), Error> {
    assert!(!path.as_os_str().is_empty());
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
                return Err(Error::Policy("rustc-wrapper-stage-cleanup-path-invalid".to_string()));
            }
            fs::remove_dir_all(path).map_err(|source| Error::Io {
                context: "remove-wrapper-stage".to_string(),
                source,
            })?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(Error::Io {
                context: "stat-wrapper-stage".to_string(),
                source,
            });
        }
    }
    assert!(!path.exists());
    Ok(())
}

fn output_parent_is_admitted(destination: &str, roots: &[String]) -> bool {
    assert!(!destination.is_empty());
    assert!(!roots.is_empty());
    let Some(parent) = Path::new(destination).parent() else {
        return false;
    };
    let Ok(parent_meta) = fs::symlink_metadata(parent) else {
        return false;
    };
    if parent_meta.file_type().is_symlink() || !parent_meta.file_type().is_dir() {
        return false;
    }
    let Ok(canonical_parent) = fs::canonicalize(parent) else {
        return false;
    };
    if canonical_parent != parent {
        return false;
    }
    for root in roots {
        let root_path = Path::new(root);
        let Ok(canonical_root) = fs::canonicalize(root_path) else {
            continue;
        };
        if canonical_root != root_path {
            continue;
        }
        if canonical_parent.starts_with(&canonical_root) {
            return true;
        }
    }
    false
}

fn path_entry_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn path_is_within_roots(path: &str, roots: &[String]) -> bool {
    roots
        .iter()
        .any(|root| path == root || path.strip_prefix(root).is_some_and(|remainder| remainder.starts_with('/')))
}

fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(EXIT_PROTOCOL_FAILURE)
}

fn peer_uid(stream: &UnixStream) -> Result<u32, Error> {
    let mut credentials = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut credential_length_bytes = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>())
        .map_err(|_| Error::Bound("rustc-wrapper-peer-credential-size-unrepresentable".to_string()))?;
    // SAFETY: `credentials` and `length` are valid writable buffers for
    // SO_PEERCRED, and `stream` owns a live Unix-domain socket descriptor.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::addr_of_mut!(credentials).cast(),
            std::ptr::addr_of_mut!(credential_length_bytes),
        )
    };
    if result != 0 || usize::try_from(credential_length_bytes).ok() != Some(std::mem::size_of::<libc::ucred>()) {
        return Err(Error::Protocol("rustc-wrapper-peer-credentials-unavailable".to_string()));
    }
    assert!(credentials.pid > 0);
    Ok(credentials.uid)
}

extern "C" fn shutdown_signal_handler(_signal: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_shutdown_handlers() -> Result<(), Error> {
    let handler = shutdown_signal_handler as extern "C" fn(libc::c_int);
    let handler = handler as *const ();
    let handler = handler as libc::sighandler_t;
    // SAFETY: The handler only performs an atomic store, which is
    // async-signal-safe for this lock-free static atomic on supported targets.
    let term_previous = unsafe { libc::signal(libc::SIGTERM, handler) };
    // SAFETY: This installs the same bounded handler for SIGINT.
    let int_previous = unsafe { libc::signal(libc::SIGINT, handler) };
    if term_previous == libc::SIG_ERR || int_previous == libc::SIG_ERR {
        return Err(Error::Process("rustc-wrapper-signal-handler-install-failed".to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_round_trip_is_exact() {
        let value = vec!["alpha".to_string(), "beta".to_string()];
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &value, 1_024).unwrap();
        let decoded = read_frame::<Vec<String>>(&mut bytes.as_slice(), 1_024).unwrap();
        assert_eq!(decoded, value);
        assert!(bytes.len() > FRAME_PREFIX_BYTES);
    }

    #[test]
    fn framing_rejects_oversized_prefix_before_allocation() {
        let mut bytes = (2_048_u64).to_be_bytes().to_vec();
        bytes.extend_from_slice(b"{}");
        let error = read_frame::<serde_json::Value>(&mut bytes.as_slice(), 1_024).unwrap_err();
        assert!(matches!(error, Error::Bound(_)));
        assert!(error.to_string().contains("frame-size-invalid"));
    }

    #[test]
    fn framing_rejects_truncated_prefix_and_payload() {
        const FRAME_LIMIT_BYTES: u64 = 1_024;
        const DECLARED_PAYLOAD_BYTES: u64 = 4;
        let truncated_prefix = [0_u8; FRAME_PREFIX_BYTES - 1];
        let prefix_error = read_frame::<serde_json::Value>(&mut truncated_prefix.as_slice(), FRAME_LIMIT_BYTES)
            .expect_err("a truncated prefix must fail");
        assert!(prefix_error.to_string().contains("read-protocol-frame-prefix"));

        let mut truncated_payload = DECLARED_PAYLOAD_BYTES.to_be_bytes().to_vec();
        truncated_payload.extend_from_slice(b"{}");
        let payload_error = read_frame::<serde_json::Value>(&mut truncated_payload.as_slice(), FRAME_LIMIT_BYTES)
            .expect_err("a truncated payload must fail");
        assert!(payload_error.to_string().contains("read-protocol-frame-body"));
    }

    #[test]
    fn directory_identity_is_canonical_and_content_bound() {
        const DIRECTORY_LIMIT_BYTES: u64 = 4_096;
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("nested")).unwrap();
        fs::write(root.path().join("alpha"), b"alpha").unwrap();
        fs::write(root.path().join("nested/beta"), b"beta").unwrap();
        let first =
            declared_input_digest_blake3(root.path(), DeclaredInputKind::Directory, DIRECTORY_LIMIT_BYTES).unwrap();
        let second =
            declared_input_digest_blake3(root.path(), DeclaredInputKind::Directory, DIRECTORY_LIMIT_BYTES).unwrap();
        assert_eq!(first, second);
        fs::write(root.path().join("nested/beta"), b"changed").unwrap();
        let changed =
            declared_input_digest_blake3(root.path(), DeclaredInputKind::Directory, DIRECTORY_LIMIT_BYTES).unwrap();
        assert_ne!(first, changed);
    }

    #[test]
    fn directory_identity_rejects_byte_limit_excess() {
        const DIRECTORY_LIMIT_BYTES: u64 = 1;
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("large"), b"too-large").unwrap();
        let error =
            declared_input_digest_blake3(root.path(), DeclaredInputKind::Directory, DIRECTORY_LIMIT_BYTES).unwrap_err();
        assert!(matches!(error, Error::Bound(_)));
        assert!(error.to_string().contains("bytes-limit-exceeded"));
    }

    #[test]
    fn directory_identity_rejects_escaping_symlink() {
        const DIRECTORY_LIMIT_BYTES: u64 = 4_096;
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("../outside", root.path().join("escape")).unwrap();
        let error =
            declared_input_digest_blake3(root.path(), DeclaredInputKind::Directory, DIRECTORY_LIMIT_BYTES).unwrap_err();
        assert!(matches!(error, Error::Policy(_)));
        assert!(error.to_string().contains("symlink-escape"));
    }

    #[test]
    fn peer_credentials_reject_a_different_uid() {
        let (client, _server) = UnixStream::pair().unwrap();
        let observed_uid = peer_uid(&client).unwrap();
        let rejected_uid = observed_uid.checked_add(1).unwrap_or_else(|| observed_uid.saturating_sub(1));
        let allowed_peer_uids = [rejected_uid];
        assert_eq!(observed_uid, unsafe { libc::geteuid() });
        assert!(allowed_peer_uids.binary_search(&observed_uid).is_err());
    }

    #[test]
    fn compiler_timeout_kills_and_reaps_the_child() {
        const TIMEOUT_MILLIS: u64 = 10;
        const SLEEP_SECONDS: &str = "1";
        let mut child = Command::new(find_test_executable("sleep")).arg(SLEEP_SECONDS).spawn().unwrap();
        let (status, is_timeout) = wait_for_compiler(&mut child, TIMEOUT_MILLIS).unwrap();
        assert!(is_timeout);
        assert!(!status.success());
    }

    #[test]
    fn socket_preparation_removes_stale_socket_but_preserves_active_daemon() {
        let root = tempfile::tempdir().unwrap();
        let socket_path = root.path().join("daemon.sock");
        let stale_listener = UnixListener::bind(&socket_path).unwrap();
        drop(stale_listener);
        assert!(socket_path.exists());
        prepare_socket(socket_path.to_str().unwrap()).unwrap();
        assert!(!socket_path.exists());

        let active_listener = UnixListener::bind(&socket_path).unwrap();
        let error = prepare_socket(socket_path.to_str().unwrap()).expect_err("an active daemon must not be unlinked");
        assert!(error.to_string().contains("socket-already-active"));
        assert!(socket_path.exists());
        drop(active_listener);
    }

    #[test]
    fn socket_preparation_rejects_a_non_socket_entry() {
        let root = tempfile::tempdir().unwrap();
        let socket_path = root.path().join("daemon.sock");
        fs::write(&socket_path, b"occupied").unwrap();
        let error = prepare_socket(socket_path.to_str().unwrap()).expect_err("a file must not be replaced");
        assert!(error.to_string().contains("socket-path-occupied"));
        assert_eq!(fs::read(&socket_path).unwrap(), b"occupied");
    }

    #[test]
    fn output_rewrite_changes_only_declared_destination_space() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("out.o");
        let stage = root.path().join("stage");
        let arguments = vec![
            "-o".to_string(),
            destination.display().to_string(),
            "input.rs".to_string(),
        ];
        let contracts = vec![WrapperOutputContract {
            staged_relative_path: "out.o".to_string(),
            destination_path: destination.display().to_string(),
            kind: WrapperArtifactKind::File,
            max_bytes: 1_024,
            executable: false,
        }];
        let rewritten =
            rewrite_output_arguments(&arguments, &contracts, root.path().to_str().unwrap(), &stage).unwrap();
        assert_eq!(rewritten[0], "-o");
        assert_eq!(rewritten[1], stage.join("out.o").display().to_string());
        assert_eq!(rewritten[2], "input.rs");
    }

    #[test]
    fn output_rewrite_rejects_unbound_arguments() {
        let root = tempfile::tempdir().unwrap();
        let contracts = vec![WrapperOutputContract {
            staged_relative_path: "out.o".to_string(),
            destination_path: root.path().join("out.o").display().to_string(),
            kind: WrapperArtifactKind::File,
            max_bytes: 1_024,
            executable: false,
        }];
        let error = rewrite_output_arguments(
            &["input.rs".to_string()],
            &contracts,
            root.path().to_str().unwrap(),
            &root.path().join("stage"),
        )
        .unwrap_err();
        assert!(matches!(error, Error::Policy(_)));
        assert!(error.to_string().contains("not-rewritten"));
    }

    #[test]
    fn failed_multi_output_commit_rolls_back_prior_moves() {
        const OUTPUT_LIMIT_BYTES: u64 = 1_024;
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("first"), b"first").unwrap();
        let contracts = [
            WrapperOutputContract {
                staged_relative_path: "first".to_string(),
                destination_path: root.path().join("first.out").display().to_string(),
                kind: WrapperArtifactKind::File,
                max_bytes: OUTPUT_LIMIT_BYTES,
                executable: false,
            },
            WrapperOutputContract {
                staged_relative_path: "missing".to_string(),
                destination_path: root.path().join("second.out").display().to_string(),
                kind: WrapperArtifactKind::File,
                max_bytes: OUTPUT_LIMIT_BYTES,
                executable: false,
            },
        ];
        let error = commit_staged_outputs(&stage, &contracts).unwrap_err();
        assert!(error.to_string().contains("commit-staged-output"));
        assert!(stage.join("first").is_file());
        assert!(!root.path().join("first.out").exists());
    }

    #[test]
    fn stale_destination_is_not_clobbered() {
        const OUTPUT_LIMIT_BYTES: u64 = 1_024;
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        let destination = root.path().join("output.bin");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("output.bin"), b"new-output").unwrap();
        fs::write(&destination, b"cargo-owned-output").unwrap();
        let contract = WrapperOutputContract {
            staged_relative_path: "output.bin".to_string(),
            destination_path: destination.display().to_string(),
            kind: WrapperArtifactKind::File,
            max_bytes: OUTPUT_LIMIT_BYTES,
            executable: false,
        };
        let error = commit_staged_outputs(&stage, &[contract]).expect_err("a stale destination must block commit");
        assert!(error.to_string().contains("destination-exists"));
        assert_eq!(fs::read(&destination).unwrap(), b"cargo-owned-output");
        assert_eq!(fs::read(stage.join("output.bin")).unwrap(), b"new-output");
    }

    #[test]
    fn concurrent_distinct_single_output_commits_do_not_collide() {
        const OUTPUT_LIMIT_BYTES: u64 = 1_024;
        const COMMIT_COUNT: usize = 2;
        let root = tempfile::tempdir().unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(COMMIT_COUNT));
        let mut workers = Vec::with_capacity(COMMIT_COUNT);
        for output_index in 0..COMMIT_COUNT {
            let stage = root.path().join(format!("stage-{output_index}"));
            let destination = root.path().join(format!("output-{output_index}.bin"));
            fs::create_dir(&stage).unwrap();
            fs::write(stage.join("output.bin"), output_index.to_string()).unwrap();
            let worker_barrier = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let contract = WrapperOutputContract {
                    staged_relative_path: "output.bin".to_string(),
                    destination_path: destination.display().to_string(),
                    kind: WrapperArtifactKind::File,
                    max_bytes: OUTPUT_LIMIT_BYTES,
                    executable: false,
                };
                worker_barrier.wait();
                commit_staged_outputs(&stage, &[contract])
            }));
        }
        for worker in workers {
            worker.join().unwrap().unwrap();
        }
        for output_index in 0..COMMIT_COUNT {
            assert_eq!(
                fs::read_to_string(root.path().join(format!("output-{output_index}.bin"))).unwrap(),
                output_index.to_string()
            );
        }
    }

    #[test]
    fn concurrent_same_destination_commit_has_one_winner_without_clobber() {
        const OUTPUT_LIMIT_BYTES: u64 = 1_024;
        const COMMIT_COUNT: usize = 2;
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("output.bin");
        let barrier = Arc::new(std::sync::Barrier::new(COMMIT_COUNT));
        let mut workers = Vec::with_capacity(COMMIT_COUNT);
        for output_index in 0..COMMIT_COUNT {
            let stage = root.path().join(format!("stage-race-{output_index}"));
            fs::create_dir(&stage).unwrap();
            fs::write(stage.join("output.bin"), output_index.to_string()).unwrap();
            let worker_barrier = Arc::clone(&barrier);
            let worker_destination = destination.clone();
            workers.push(thread::spawn(move || {
                let contract = WrapperOutputContract {
                    staged_relative_path: "output.bin".to_string(),
                    destination_path: worker_destination.display().to_string(),
                    kind: WrapperArtifactKind::File,
                    max_bytes: OUTPUT_LIMIT_BYTES,
                    executable: false,
                };
                worker_barrier.wait();
                commit_staged_outputs(&stage, &[contract])
            }));
        }
        let results = workers.into_iter().map(|worker| worker.join().unwrap()).collect::<Vec<_>>();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
        let published = fs::read_to_string(destination).unwrap();
        assert!(published == "0" || published == "1");
    }

    #[test]
    fn signing_key_decoder_accepts_lower_hex_and_rejects_upper_hex() {
        let lower = vec![b'a'; SIGNING_KEY_HEX_BYTES];
        let upper = vec![b'A'; SIGNING_KEY_HEX_BYTES];
        assert_eq!(decode_hex(&lower).unwrap().len(), SIGNING_KEY_BYTES);
        assert!(decode_hex(&upper).is_err());

        let dir = tempfile::tempdir().unwrap();
        let hex_with_newline = dir.path().join("iroh-secret.key");
        let seed = [0xab_u8; SIGNING_KEY_BYTES];
        let hex_text = format!("{}\n", data_encoding::HEXLOWER.encode(&seed));
        fs::write(&hex_with_newline, hex_text.as_bytes()).unwrap();
        let loaded = load_signing_key(&hex_with_newline).unwrap();
        assert_eq!(loaded.to_bytes(), seed);
    }

    #[test]
    fn signing_key_loads_from_credentials_directory_when_policy_path_unset() {
        let creds_dir = tempfile::tempdir().unwrap();
        let seed = [0x3c_u8; SIGNING_KEY_BYTES];
        let cred_file = creds_dir.path().join(IROH_SECRET_KEY_CREDENTIAL_NAME);
        fs::write(&cred_file, format!("{}\n", data_encoding::HEXLOWER.encode(&seed))).unwrap();

        let creds_dir_str = creds_dir.path().to_str().unwrap();
        let resolved = resolve_signing_key_path(None, Some(creds_dir_str)).unwrap();
        assert_eq!(resolved.as_deref(), Some(cred_file.as_path()));

        let loaded = load_signing_key_with_credentials_dir(None, Some(creds_dir_str)).unwrap();
        assert_eq!(loaded.to_bytes(), seed);
    }

    #[test]
    fn signing_key_credentials_directory_takes_precedence_over_unreadable_disk_path() {
        let creds_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let cred_seed = [0x5a_u8; SIGNING_KEY_BYTES];
        let cred_file = creds_dir.path().join(IROH_SECRET_KEY_CREDENTIAL_NAME);
        fs::write(&cred_file, cred_seed).unwrap();

        // Simulate a raw disk path that does not exist or is inaccessible to the service user.
        let missing_disk_path = disk_dir.path().join("unreadable-iroh-secret.key");
        let loaded = load_signing_key_with_credentials_dir(
            Some(missing_disk_path.to_str().unwrap()),
            Some(creds_dir.path().to_str().unwrap()),
        )
        .unwrap();
        assert_eq!(loaded.to_bytes(), cred_seed);
    }

    #[test]
    fn signing_key_falls_back_to_policy_path_when_credentials_directory_missing_or_empty() {
        let empty_creds_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let disk_seed = [0x7e_u8; SIGNING_KEY_BYTES];
        let disk_key = disk_dir.path().join("iroh-secret.key");
        fs::write(&disk_key, format!("{}\n", data_encoding::HEXLOWER.encode(&disk_seed))).unwrap();
        let disk_key_str = disk_key.to_str().unwrap();

        assert_eq!(load_signing_key_with_credentials_dir(Some(disk_key_str), None).unwrap().to_bytes(), disk_seed);
        assert_eq!(
            load_signing_key_with_credentials_dir(Some(disk_key_str), Some("   ")).unwrap().to_bytes(),
            disk_seed
        );
        assert_eq!(
            load_signing_key_with_credentials_dir(Some(disk_key_str), Some(empty_creds_dir.path().to_str().unwrap()))
                .unwrap()
                .to_bytes(),
            disk_seed
        );
        assert!(load_signing_key_with_credentials_dir(None, None).is_err());
    }

    #[test]
    fn signing_key_credentials_directory_fails_closed_on_corrupt_empty_symlink_or_traversal() {
        let disk_dir = tempfile::tempdir().unwrap();
        let valid_disk_seed = [0x91_u8; SIGNING_KEY_BYTES];
        let valid_disk_key = disk_dir.path().join("iroh-secret.key");
        fs::write(&valid_disk_key, valid_disk_seed).unwrap();
        let disk_key_str = valid_disk_key.to_str().unwrap();

        // Empty credential file must fail closed (never silently fall back to disk path).
        let empty_dir = tempfile::tempdir().unwrap();
        fs::write(empty_dir.path().join(IROH_SECRET_KEY_CREDENTIAL_NAME), b"").unwrap();
        assert!(
            load_signing_key_with_credentials_dir(Some(disk_key_str), Some(empty_dir.path().to_str().unwrap()))
                .is_err()
        );

        // Corrupt credential file must fail closed.
        let corrupt_dir = tempfile::tempdir().unwrap();
        fs::write(corrupt_dir.path().join(IROH_SECRET_KEY_CREDENTIAL_NAME), b"not-a-valid-key\n").unwrap();
        assert!(
            load_signing_key_with_credentials_dir(Some(disk_key_str), Some(corrupt_dir.path().to_str().unwrap()))
                .is_err()
        );

        // Symlink inside CREDENTIALS_DIRECTORY must fail closed.
        let symlink_dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&valid_disk_key, symlink_dir.path().join(IROH_SECRET_KEY_CREDENTIAL_NAME)).unwrap();
        assert!(
            load_signing_key_with_credentials_dir(Some(disk_key_str), Some(symlink_dir.path().to_str().unwrap()))
                .is_err()
        );

        // Symlinked CREDENTIALS_DIRECTORY parent itself must fail closed.
        let real_creds_dir = tempfile::tempdir().unwrap();
        fs::write(real_creds_dir.path().join(IROH_SECRET_KEY_CREDENTIAL_NAME), valid_disk_seed).unwrap();
        let symlink_parent_holder = tempfile::tempdir().unwrap();
        let symlinked_creds_dir = symlink_parent_holder.path().join("creds-link");
        std::os::unix::fs::symlink(real_creds_dir.path(), &symlinked_creds_dir).unwrap();
        assert!(
            load_signing_key_with_credentials_dir(Some(disk_key_str), Some(symlinked_creds_dir.to_str().unwrap()))
                .is_err()
        );

        // Traversal, relative, and control-byte paths in CREDENTIALS_DIRECTORY must fail closed.
        for bad_dir in [
            "relative/creds",
            "/run/credentials/../etc",
            "/run/creds\nfoo",
            "/run/creds\0foo",
        ] {
            assert!(
                load_signing_key_with_credentials_dir(Some(disk_key_str), Some(bad_dir)).is_err(),
                "must reject invalid credentials_dir {bad_dir:?}"
            );
        }
    }

    #[test]
    fn production_bubblewrap_subprocess_clears_ambient_environment_and_writes_only_admitted_root() {
        const ARTIFACT_LIMIT_BYTES: u64 = 1_048_576;
        const EXECUTABLE_LIMIT_BYTES: u64 = crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES;
        const ELAPSED_LIMIT_MILLIS: u64 = 5_000;
        const STREAM_LIMIT_BYTES: u64 = 4_096;
        const COMPILER_FAILURE_STATUS: i32 = 23;
        const NETWORK_LEAK_STATUS: i32 = 66;
        const EXPECTED_OUTPUT: &[u8] = b"production-bwrap";
        const EXPECTED_STDERR: &[u8] = b"compiler-stderr";
        const EXPECTED_STDOUT: &[u8] = b"compiler-stdout";
        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_str().unwrap().to_string();
        let work_root = root.path().join("work");
        let stage_root = root.path().join("stage");
        fs::create_dir(&work_root).unwrap();
        fs::create_dir(&stage_root).unwrap();
        let output_path = stage_root.join("output.bin");
        let output_text = output_path.to_str().unwrap().to_string();
        let undeclared_path = root.path().join("undeclared-secret");
        fs::write(&undeclared_path, b"must-not-be-visible").unwrap();
        let network_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let network_port = network_listener.local_addr().unwrap().port();
        let bwrap_path = find_test_executable(BWRAP_BASENAME);
        let bwrap_text = bwrap_path.to_str().unwrap().to_string();
        let bwrap_digest = hash_file_bounded(&bwrap_path, ARTIFACT_LIMIT_BYTES).unwrap();
        let shell_path = fs::canonicalize(find_test_executable("sh")).unwrap();
        let shell_text = shell_path.to_str().unwrap().to_string();
        let shell_digest = hash_file_bounded(&shell_path, EXECUTABLE_LIMIT_BYTES).unwrap();
        let mut readable_roots = vec!["/nix/store".to_string(), root_text.clone()];
        readable_roots.sort();
        let effects = crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
            filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
            network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
            clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
        };
        let limits = crunch_rust_cache_core::wrapper::WrapperResourceLimits {
            elapsed_millis: ELAPSED_LIMIT_MILLIS,
            stdout_bytes: STREAM_LIMIT_BYTES,
            stderr_bytes: STREAM_LIMIT_BYTES,
            artifact_bytes: ARTIFACT_LIMIT_BYTES,
        };
        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "production-bwrap-test-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::Off,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots,
            writable_roots: vec![root_text.clone()],
            allowed_environment: vec!["SAFE".to_string()],
            effects,
            limits,
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: bwrap_text,
            sandbox_program_blake3: bwrap_digest.clone(),
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: false,
            local_writes_enabled: false,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: false,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: false,
            synthesize_cargo_contracts: false,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();
        let compiler_script = format!(
            "test \"$SAFE\" = admitted; test -z \"${{FORBIDDEN+x}}\"; test ! -e \"$2\"; if (: >\"/dev/tcp/127.0.0.1/$3\") 2>/dev/null; then exit {NETWORK_LEAK_STATUS}; fi; printf production-bwrap > \"$1\"; printf compiler-stdout; printf compiler-stderr >&2; exit {COMPILER_FAILURE_STATUS}"
        );
        let arguments = vec![
            "-c".to_string(),
            compiler_script,
            "mantle-bwrap-test".to_string(),
            output_text.clone(),
            undeclared_path.display().to_string(),
            network_port.to_string(),
        ];
        let request = seal_wrapper_request(WrapperRequestInput {
            manifest_path: None,
            expected_manifest_ref: None,
            real_compiler_path: shell_text,
            arguments: arguments.clone(),
            admitted_environment: BTreeMap::from([("SAFE".to_string(), "admitted".to_string())]),
            working_directory: work_root.display().to_string(),
            output_contracts: vec![WrapperOutputContract {
                staged_relative_path: "output.bin".to_string(),
                destination_path: output_text,
                kind: WrapperArtifactKind::File,
                max_bytes: ARTIFACT_LIMIT_BYTES,
                executable: false,
            }],
        })
        .unwrap();
        let declared_inputs = vec![
            DeclaredInput {
                role: "compiler".to_string(),
                path: shell_path.display().to_string(),
                kind: DeclaredInputKind::File,
                digest_blake3: shell_digest,
            },
            DeclaredInput {
                role: "sysroot".to_string(),
                path: "/nix/store".to_string(),
                kind: DeclaredInputKind::Directory,
                digest_blake3: bwrap_digest,
            },
        ];
        assert!(enforcement_is_available(&policy));
        let command = sandbox_command(&policy, &request, &declared_inputs, &stage_root, &arguments).unwrap();
        let command_arguments =
            command.get_args().map(|argument| argument.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert!(command_arguments.iter().any(|argument| argument == "--unshare-net"));
        assert!(
            !command_arguments
                .windows(3)
                .any(|arguments| { arguments[0] == "--ro-bind" && arguments[1] == root.path().to_string_lossy() })
        );
        assert!(
            command_arguments
                .windows(3)
                .any(|arguments| { arguments[0] == "--bind" && arguments[1] == stage_root.to_string_lossy() })
        );
        let options = DaemonOptions {
            policy_path: write_policy_fixture(root.path(), &policy),
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };
        let context = open_daemon_context(&options).unwrap();
        let output = execute_compiler(&context, &request, &declared_inputs, &stage_root, &arguments).unwrap();
        assert_eq!(output.status, COMPILER_FAILURE_STATUS);
        assert!(!output.did_timeout);
        assert_eq!(output.stdout, EXPECTED_STDOUT);
        assert_eq!(output.stderr, EXPECTED_STDERR);
        assert_eq!(fs::read(&output_path).unwrap(), EXPECTED_OUTPUT);
    }

    #[test]
    fn production_bubblewrap_enforces_canonical_hostname_env_and_namespace_isolation() {
        const ARTIFACT_LIMIT_BYTES: u64 = 1_048_576;
        const EXECUTABLE_LIMIT_BYTES: u64 = crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES;
        const ELAPSED_LIMIT_MILLIS: u64 = 5_000;
        const STREAM_LIMIT_BYTES: u64 = 4_096;
        const NETWORK_LEAK_STATUS: i32 = 66;
        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_str().unwrap().to_string();
        let work_root = root.path().join("work");
        let stage_root = root.path().join("stage");
        fs::create_dir(&work_root).unwrap();
        fs::create_dir(&stage_root).unwrap();
        let output_path = stage_root.join("probe.txt");
        let output_text = output_path.to_str().unwrap().to_string();
        let network_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let network_port = network_listener.local_addr().unwrap().port();
        let bwrap_path = find_test_executable(BWRAP_BASENAME);
        let bwrap_text = bwrap_path.to_str().unwrap().to_string();
        let bwrap_digest = hash_file_bounded(&bwrap_path, ARTIFACT_LIMIT_BYTES).unwrap();
        let shell_path = fs::canonicalize(find_test_executable("sh")).unwrap();
        let shell_text = shell_path.to_str().unwrap().to_string();
        let shell_digest = hash_file_bounded(&shell_path, EXECUTABLE_LIMIT_BYTES).unwrap();
        let mut readable_roots = vec!["/nix/store".to_string(), root_text.clone()];
        readable_roots.sort();
        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "production-bwrap-canonical-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::Off,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots,
            writable_roots: vec![root_text.clone()],
            allowed_environment: vec!["SOURCE_DATE_EPOCH".to_string()],
            effects: crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            },
            limits: crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: ELAPSED_LIMIT_MILLIS,
                stdout_bytes: STREAM_LIMIT_BYTES,
                stderr_bytes: STREAM_LIMIT_BYTES,
                artifact_bytes: ARTIFACT_LIMIT_BYTES,
            },
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: bwrap_text,
            sandbox_program_blake3: bwrap_digest.clone(),
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: false,
            local_writes_enabled: false,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: false,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: false,
            synthesize_cargo_contracts: false,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();

        let probe_script = format!(
            "read -r h < /proc/sys/kernel/hostname; \
             if (: >\"/dev/tcp/127.0.0.1/$2\") 2>/dev/null; then exit {NETWORK_LEAK_STATUS}; fi; \
             printf 'host=%s|epoch=%s|lc_all=%s|lang=%s|tz=%s|pid=%s' \"$h\" \"$SOURCE_DATE_EPOCH\" \"$LC_ALL\" \"$LANG\" \"$TZ\" \"$$\" > \"$1\""
        );
        let arguments = vec![
            "-c".to_string(),
            probe_script,
            "mantle-bwrap-canonical-probe".to_string(),
            output_text.clone(),
            network_port.to_string(),
        ];
        let request = seal_wrapper_request(WrapperRequestInput {
            manifest_path: None,
            expected_manifest_ref: None,
            real_compiler_path: shell_text.clone(),
            arguments: arguments.clone(),
            admitted_environment: BTreeMap::new(),
            working_directory: work_root.display().to_string(),
            output_contracts: vec![WrapperOutputContract {
                staged_relative_path: "probe.txt".to_string(),
                destination_path: output_text.clone(),
                kind: WrapperArtifactKind::File,
                max_bytes: ARTIFACT_LIMIT_BYTES,
                executable: false,
            }],
        })
        .unwrap();
        let declared_inputs = vec![
            DeclaredInput {
                role: "compiler".to_string(),
                path: shell_path.display().to_string(),
                kind: DeclaredInputKind::File,
                digest_blake3: shell_digest,
            },
            DeclaredInput {
                role: "sysroot".to_string(),
                path: "/nix/store".to_string(),
                kind: DeclaredInputKind::Directory,
                digest_blake3: bwrap_digest,
            },
        ];

        let command = sandbox_command(&policy, &request, &declared_inputs, &stage_root, &arguments).unwrap();
        let command_args: Vec<String> = command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        for required_flag in [
            "--unshare-user",
            "--unshare-uts",
            "--hostname",
            CANONICAL_SANDBOX_HOSTNAME,
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-net",
        ] {
            assert!(
                command_args.iter().any(|arg| arg == required_flag),
                "bwrap args missing {required_flag}: {command_args:?}"
            );
        }

        let options = DaemonOptions {
            policy_path: write_policy_fixture(root.path(), &policy),
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };
        let context = open_daemon_context(&options).unwrap();
        let output = execute_compiler(&context, &request, &declared_inputs, &stage_root, &arguments).unwrap();
        assert_eq!(output.status, 0, "stderr={}", String::from_utf8_lossy(&output.stderr));
        let observed = fs::read_to_string(&output_path).unwrap();
        assert!(
            observed.starts_with("host=mantle-build|epoch=1|lc_all=C|lang=C|tz=UTC|pid="),
            "unexpected canonical sandbox observation: {observed}"
        );
        let sandbox_pid: u32 = observed.rsplit_once("|pid=").unwrap().1.parse().unwrap();
        assert!(sandbox_pid <= 4, "expected isolated PID namespace (low PID), got {sandbox_pid}");

        // Verify explicit admitted_environment overrides default SOURCE_DATE_EPOCH while preserving other
        // defaults.
        let override_request = seal_wrapper_request(WrapperRequestInput {
            manifest_path: None,
            expected_manifest_ref: None,
            real_compiler_path: shell_text,
            arguments: arguments.clone(),
            admitted_environment: BTreeMap::from([("SOURCE_DATE_EPOCH".to_string(), "1700000000".to_string())]),
            working_directory: work_root.display().to_string(),
            output_contracts: vec![WrapperOutputContract {
                staged_relative_path: "probe.txt".to_string(),
                destination_path: output_text,
                kind: WrapperArtifactKind::File,
                max_bytes: ARTIFACT_LIMIT_BYTES,
                executable: false,
            }],
        })
        .unwrap();
        let override_out =
            execute_compiler(&context, &override_request, &declared_inputs, &stage_root, &arguments).unwrap();
        assert_eq!(override_out.status, 0);
        let override_observed = fs::read_to_string(&output_path).unwrap();
        assert!(
            override_observed.starts_with("host=mantle-build|epoch=1700000000|lc_all=C|lang=C|tz=UTC|pid="),
            "unexpected override observation: {override_observed}"
        );
    }

    #[test]
    fn crunch_rust_cache_core_adoption_compiles_then_reuses_local_castore_result() {
        const INPUT_BYTES: &[u8] = include_bytes!("../../crunch-rust-cache-core/Cargo.toml");
        const ARTIFACT_LIMIT_BYTES: u64 = 16_777_216;
        const STREAM_LIMIT_BYTES: u64 = 4_096;
        const ELAPSED_LIMIT_MILLIS: u64 = 5_000;
        const STARTUP_BASELINE_MILLIS: u128 = 5_000;
        const LOCAL_HIT_BASELINE_MILLIS: u128 = 2_000;
        const BENCHMARK_SAMPLE_COUNT: usize = 5;
        const BENCHMARK_CONCURRENCY: u32 = 1;
        const SIGNING_KEY_BYTE: u8 = 7;
        let root = tempfile::tempdir().unwrap();
        let input_path = root.path().join("input.bin");
        let output_path = root.path().join("output.bin");
        let sandbox_path = root.path().join("sandbox-adapter");
        let manifest_path = root.path().join("manifest.json");
        fs::write(&input_path, INPUT_BYTES).unwrap();
        fs::write(&sandbox_path, b"#!/bin/sh\ntest \"$1\" = \"--\" || exit 64\nshift\nexec \"$@\"\n").unwrap();
        fs::set_permissions(&sandbox_path, fs::Permissions::from_mode(0o700)).unwrap();
        let compiler_path = root.path().join("cp");
        fs::copy(find_test_executable("cp"), &compiler_path).unwrap();
        fs::set_permissions(&compiler_path, fs::Permissions::from_mode(0o700)).unwrap();
        let compiler_digest =
            hash_file_bounded(&compiler_path, crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES).unwrap();
        let source_digest = hash_file_bounded(&input_path, ARTIFACT_LIMIT_BYTES).unwrap();
        let sandbox_digest = hash_file_bounded(&sandbox_path, ARTIFACT_LIMIT_BYTES).unwrap();
        let root_text = root.path().to_str().unwrap().to_string();
        let compiler_text = compiler_path.to_str().unwrap().to_string();
        let input_text = input_path.to_str().unwrap().to_string();
        let output_text = output_path.to_str().unwrap().to_string();
        let sandbox_text = sandbox_path.to_str().unwrap().to_string();
        let readable_roots = vec![root_text.clone()];
        let action = crunch_rust_cache_core::canonical_rust_action(crunch_rust_cache_core::RustUnitActionInput {
            unit_id: "unit-daemon-test".to_string(),
            package_id: "crunch-rust-cache-core-0.1.0".to_string(),
            crate_name: "crunch_rust_cache_core".to_string(),
            target_kind: "lib".to_string(),
            execution_kind: "target".to_string(),
            host_triple: "x86_64-unknown-linux-gnu".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            profile: "test".to_string(),
            mode: "build".to_string(),
            features: Vec::new(),
            source_digest_blake3: source_digest.clone(),
            compiler_digest_blake3: compiler_digest.clone(),
            compiler_version_digest_blake3: compiler_digest.clone(),
            toolchain_closure_digest_blake3: compiler_digest.clone(),
            execution_platform_digest_blake3: compiler_digest.clone(),
            semantic_arguments: vec![crunch_rust_cache_core::RustSemanticArgument {
                value: "copy-declared-input".to_string(),
                contains_absolute_path: false,
                absolute_paths_classified: false,
            }],
            admitted_environment: BTreeMap::new(),
            dependency_artifacts: Vec::new(),
            host_artifacts: Vec::new(),
            build_script_facts: Vec::new(),
            native_link_facts: Vec::new(),
            compiler_policy_digest_blake3: sandbox_digest.clone(),
        })
        .unwrap();
        let limits = crunch_rust_cache_core::wrapper::WrapperResourceLimits {
            elapsed_millis: ELAPSED_LIMIT_MILLIS,
            stdout_bytes: STREAM_LIMIT_BYTES,
            stderr_bytes: STREAM_LIMIT_BYTES,
            artifact_bytes: ARTIFACT_LIMIT_BYTES,
        };
        let effects = crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
            filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
            network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
            clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
        };
        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "daemon-test-policy-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::LocalReadWrite,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots,
            writable_roots: vec![root_text.clone()],
            allowed_environment: Vec::new(),
            effects: effects.clone(),
            limits: limits.clone(),
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: sandbox_text,
            sandbox_program_blake3: sandbox_digest,
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: true,
            local_writes_enabled: true,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: false,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: false,
            synthesize_cargo_contracts: false,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();
        let arguments = vec![input_text.clone(), output_text.clone()];
        let output_contracts = vec![WrapperOutputContract {
            staged_relative_path: "output.bin".to_string(),
            destination_path: output_text,
            kind: WrapperArtifactKind::File,
            max_bytes: ARTIFACT_LIMIT_BYTES,
            executable: false,
        }];
        let declared_inputs = vec![
            DeclaredInput {
                role: "compiler".to_string(),
                path: compiler_text.clone(),
                kind: DeclaredInputKind::File,
                digest_blake3: compiler_digest.clone(),
            },
            DeclaredInput {
                role: "source".to_string(),
                path: input_text.clone(),
                kind: DeclaredInputKind::File,
                digest_blake3: source_digest.clone(),
            },
            DeclaredInput {
                role: "sysroot".to_string(),
                path: compiler_text.clone(),
                kind: DeclaredInputKind::File,
                digest_blake3: compiler_digest,
            },
        ];
        let arguments_blake3 = arguments_identity_blake3(&arguments).unwrap();
        let action =
            canonical_wrapper_action(action.input, &arguments_blake3, &declared_inputs, &output_contracts).unwrap();
        let manifest = seal_wrapper_manifest(WrapperInvocationManifestInput {
            policy_id: policy.policy_id.clone(),
            action,
            real_compiler_path: compiler_text.clone(),
            arguments_blake3,
            environment_blake3: environment_identity_blake3(&BTreeMap::new()).unwrap(),
            working_directory: root_text.clone(),
            readable_roots: policy.readable_roots.clone(),
            writable_roots: policy.writable_roots.clone(),
            declared_inputs,
            output_contracts: output_contracts.clone(),
            effects,
            limits,
        })
        .unwrap();
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let request = seal_wrapper_request(WrapperRequestInput {
            manifest_path: Some(manifest_path.display().to_string()),
            expected_manifest_ref: Some(manifest.manifest_ref.clone()),
            real_compiler_path: compiler_text,
            arguments,
            admitted_environment: BTreeMap::new(),
            working_directory: root_text,
            output_contracts,
        })
        .unwrap();
        let options = DaemonOptions {
            policy_path: write_policy_fixture(root.path(), &policy),
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };
        run_test_daemon_shutdown(options.clone(), &policy);
        run_test_daemon_rejected_connection(options.clone(), &policy, &[0_u8; 4]);
        let mut invalid_json = (4_u64).to_be_bytes().to_vec();
        invalid_json.extend_from_slice(b"bad!");
        run_test_daemon_rejected_connection(options.clone(), &policy, &invalid_json);
        let startup_started = std::time::Instant::now();
        let first = run_test_daemon_request_observed(options.clone(), policy.clone(), request.clone());
        let startup_elapsed = startup_started.elapsed();
        assert_eq!(first.disposition, WrapperDisposition::Compiled);
        assert_eq!(first.compiler_status, 0, "{}", String::from_utf8_lossy(&first.stderr));
        assert_eq!(fs::read(&output_path).unwrap(), INPUT_BYTES);
        assert!(first.receipt_ref.is_some());
        assert!(startup_elapsed.as_millis() <= STARTUP_BASELINE_MILLIS);
        let cold_samples = vec![startup_elapsed.as_micros()];

        let mut local_hit_samples = Vec::with_capacity(BENCHMARK_SAMPLE_COUNT);
        for _ in 0..BENCHMARK_SAMPLE_COUNT {
            fs::remove_file(&output_path).unwrap();
            // The local-hit baseline covers the request round trip to a ready daemon; daemon
            // startup is bounded separately by STARTUP_BASELINE_MILLIS above.
            let (response, hit_elapsed) =
                run_test_daemon_request_timed(options.clone(), policy.clone(), request.clone());
            assert_eq!(response.disposition, WrapperDisposition::LocalHit);
            assert!(response.receipt_ref.is_some());
            assert_eq!(fs::read(&output_path).unwrap(), INPUT_BYTES);
            assert!(hit_elapsed.as_millis() <= LOCAL_HIT_BASELINE_MILLIS);
            local_hit_samples.push(hit_elapsed.as_micros());
        }

        let mut bypass_input = request.input.clone();
        bypass_input.manifest_path = None;
        bypass_input.expected_manifest_ref = None;
        bypass_input.arguments = vec!["--version".to_string()];
        let bypass_request = seal_wrapper_request(bypass_input).unwrap();
        let mut round_trip_samples = Vec::with_capacity(BENCHMARK_SAMPLE_COUNT);
        for _ in 0..BENCHMARK_SAMPLE_COUNT {
            let (response, round_trip_elapsed) =
                run_test_daemon_request_timed(options.clone(), policy.clone(), bypass_request.clone());
            round_trip_samples.push(round_trip_elapsed.as_micros());
            assert_eq!(response.disposition, WrapperDisposition::Bypass);
            assert_eq!(response.bypass_class, Some(WrapperBypassClass::CompilerQuery));
        }

        let pass_through_compiler = find_test_executable("true").into_os_string();
        let mut pass_through_samples = Vec::with_capacity(BENCHMARK_SAMPLE_COUNT);
        for _ in 0..BENCHMARK_SAMPLE_COUNT {
            let pass_through_started = std::time::Instant::now();
            let status = run_direct_compiler_strings(&pass_through_compiler, &[]).unwrap();
            pass_through_samples.push(pass_through_started.elapsed().as_micros());
            assert_eq!(status, 0);
        }

        let shared_root = root.path().join("shared");
        let shared_source = Arc::new(DirectoryRustResultSource::open(shared_root.clone(), true).unwrap());
        let producer_context = open_daemon_context(&options).unwrap();
        let seed_output = root.path().join("shared-seed");
        fs::create_dir(&seed_output).unwrap();
        fs::write(seed_output.join("output.bin"), INPUT_BYTES).unwrap();
        let producer_receipt_ref = first.receipt_ref.as_deref().unwrap();
        let result = producer_context
            .cache
            .publish_blocking(PublishRequest {
                action: &manifest.input.action,
                output_dir: &seed_output,
                producer_receipt_ref,
                policy: &producer_context.local_policy,
            })
            .unwrap();
        let signing_key = SigningKey::from_bytes(&[SIGNING_KEY_BYTE; SIGNING_KEY_BYTES]);
        let producer_policy_id = "daemon-shared-producer-policy-v1";
        let signer_name = "daemon-shared-test-key";
        let shared_policy = SharedRustCachePolicy {
            reads_enabled: true,
            publishes_enabled: true,
            max_sources: 1,
            ..SharedRustCachePolicy::default()
        };
        producer_context
            .cache
            .publish_shared_blocking(shared_source.as_ref(), SharedPublishRequest {
                result: &result,
                producer: RustResultProducerIdentity {
                    producer_id: "daemon-shared-test-producer".to_string(),
                    producer_policy_id: producer_policy_id.to_string(),
                },
                signer_name: signer_name.to_string(),
                signing_key: &signing_key,
                policy: &shared_policy,
            })
            .unwrap();

        let mut remote_policy = policy.clone();
        remote_policy.policy_id = "daemon-remote-read-test-v1".to_string();
        remote_policy.cache_mode = crunch_rust_cache_core::wrapper::WrapperCacheMode::SharedRead;
        remote_policy.local_writes_enabled = false;
        remote_policy.shared_reads_enabled = true;
        remote_policy.result_sources = vec![crunch_rust_cache_core::wrapper::WrapperResultSourcePolicy {
            priority: 0,
            source_id: shared_source.source_id().to_string(),
            kind: crunch_rust_cache_core::wrapper::WrapperResultSourceKind::Directory,
            endpoint: shared_root.display().to_string(),
        }];
        remote_policy.shared_trust_policy = Some(crunch_rust_cache_core::shared::RustResultTrustPolicy {
            schema: crunch_rust_cache_core::shared::SHARED_RUST_TRUST_POLICY_SCHEMA.to_string(),
            policy_id: "daemon-shared-test-trust-v1".to_string(),
            accepted_producer_policy_ids: vec![producer_policy_id.to_string()],
            trusted_keys: vec![crunch_rust_cache_core::shared::TrustedRustResultKey {
                signer_name: signer_name.to_string(),
                verifier_key_hex: data_encoding::HEXLOWER.encode(signing_key.verifying_key().as_bytes()),
            }],
        });
        validate_wrapper_policy(&remote_policy).unwrap();
        let mut remote_manifest_input = manifest.input.clone();
        remote_manifest_input.policy_id = remote_policy.policy_id.clone();
        let remote_manifest = seal_wrapper_manifest(remote_manifest_input).unwrap();
        fs::write(&manifest_path, serde_json::to_vec(&remote_manifest).unwrap()).unwrap();
        let mut remote_request_input = request.input.clone();
        remote_request_input.expected_manifest_ref = Some(remote_manifest.manifest_ref.clone());
        let remote_request = seal_wrapper_request(remote_request_input).unwrap();
        let remote_policy_path = write_policy_fixture(root.path(), &remote_policy);
        let mut remote_hit_samples = Vec::with_capacity(BENCHMARK_SAMPLE_COUNT);
        for sample_index in 0..BENCHMARK_SAMPLE_COUNT {
            fs::remove_file(&output_path).unwrap();
            let remote_options = DaemonOptions {
                policy_path: remote_policy_path.clone(),
                state_dir: root.path().join(format!("remote-state-{sample_index}")),
                backend: crunch_store::StoreBackend::Snix,
                store_output_dir: root.path().join(format!("remote-store-{sample_index}")),
                receipt_dir: root.path().join(format!("remote-receipts-{sample_index}")),
                run_once: true,
            };
            let remote_started = std::time::Instant::now();
            let remote = run_test_daemon_request(remote_options, remote_policy.clone(), remote_request.clone());
            let remote_elapsed = remote_started.elapsed();
            assert_eq!(remote.disposition, WrapperDisposition::SharedHit);
            assert_eq!(fs::read(&output_path).unwrap(), INPUT_BYTES);
            assert!(remote.receipt_ref.is_some());
            assert!(remote_elapsed.as_millis() <= STARTUP_BASELINE_MILLIS);
            remote_hit_samples.push(remote_elapsed.as_micros());
        }

        let artifact_bytes = u64::try_from(INPUT_BYTES.len()).unwrap();
        let cold = latency_summary(&cold_samples).unwrap();
        let local = latency_summary(&local_hit_samples).unwrap();
        let remote = latency_summary(&remote_hit_samples).unwrap();
        let round_trip = latency_summary(&round_trip_samples).unwrap();
        let pass_through = latency_summary(&pass_through_samples).unwrap();
        emit_benchmark_metric(
            "cold-miss",
            &cold_samples,
            cold,
            artifact_bytes,
            BENCHMARK_CONCURRENCY,
            ELAPSED_LIMIT_MILLIS,
        );
        emit_benchmark_metric(
            "local-hit-restoration",
            &local_hit_samples,
            local,
            artifact_bytes,
            BENCHMARK_CONCURRENCY,
            ELAPSED_LIMIT_MILLIS,
        );
        emit_benchmark_metric(
            "shared-remote-hit-restoration",
            &remote_hit_samples,
            remote,
            artifact_bytes,
            BENCHMARK_CONCURRENCY,
            ELAPSED_LIMIT_MILLIS,
        );
        emit_benchmark_metric(
            "daemon-round-trip",
            &round_trip_samples,
            round_trip,
            artifact_bytes,
            BENCHMARK_CONCURRENCY,
            ELAPSED_LIMIT_MILLIS,
        );
        emit_benchmark_metric(
            "pass-through",
            &pass_through_samples,
            pass_through,
            0,
            BENCHMARK_CONCURRENCY,
            ELAPSED_LIMIT_MILLIS,
        );
        eprintln!(
            "daemon-wrapper-benchmark-v1:workload=cold-miss-overhead:median_us={}:p95_us={}",
            cold.median_micros.saturating_sub(pass_through.median_micros),
            cold.p95_micros.saturating_sub(pass_through.p95_micros),
        );
        assert!(crunch_store::StoreBackend::Casita.profile().rust_unit_cache);
        if crunch_store::StoreBackend::Casita.profile().rust_unit_cache {
            let mut casita_policy = policy.clone();
            casita_policy.failure_mode = WrapperFailureMode::FailOpen;
            validate_wrapper_policy(&casita_policy).unwrap();
            fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
            let casita_options = DaemonOptions {
                policy_path: write_policy_fixture(root.path(), &casita_policy),
                state_dir: root.path().join("casita-state"),
                backend: crunch_store::StoreBackend::Casita,
                store_output_dir: root.path().join("casita-store"),
                receipt_dir: root.path().join("casita-receipts"),
                run_once: true,
            };
            fs::remove_file(&output_path).unwrap();
            let compiled = run_test_daemon_request(casita_options.clone(), casita_policy.clone(), request.clone());
            assert_eq!(compiled.disposition, WrapperDisposition::Compiled);
            assert_eq!(fs::read(&output_path).unwrap(), INPUT_BYTES);
            fs::remove_file(&output_path).unwrap();
            let reused = run_test_daemon_request(casita_options.clone(), casita_policy.clone(), request.clone());
            assert_eq!(reused.disposition, WrapperDisposition::LocalHit);
            assert_eq!(fs::read(&output_path).unwrap(), INPUT_BYTES);
            fs::remove_file(&output_path).unwrap();

            // Deliberate test-only misuse: raw guarded GC omits the Rust cache's retained payload.
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let guard = crunch_store::StoreMutationGuard::acquire_wait(&casita_options.state_dir).unwrap();
                let mut store = crunch_store::StoreHandle::open(StoreConfig::new(
                    crunch_store::StoreBackend::Casita,
                    casita_options.state_dir.clone(),
                    casita_options.store_output_dir.clone(),
                    STORE_PREFIX.to_string(),
                ))
                .await
                .unwrap();
                store.recover_casita_gc_under_guard(&guard).await.unwrap();
                let plan = store.garbage_collect_under_guard(&guard, None).await.unwrap();
                assert!(
                    store.garbage_collect_under_guard(&guard, Some(&plan.plan_id)).await.unwrap().execution_complete
                );
            });
            let refused = run_test_daemon_request(casita_options.clone(), casita_policy.clone(), request.clone());
            assert_eq!(refused.disposition, WrapperDisposition::Rejected, "{refused:?}");
            assert_eq!(refused.compiler_status, EXIT_PROTOCOL_FAILURE);
            assert_eq!(refused.reason_codes, vec![CASITA_ROOT_MISSING.to_string()]);
            assert_eq!(refused.stderr, format!("mantle-rustc-wrapper:rejected:{CASITA_ROOT_MISSING}\n").into_bytes());
            assert!(refused.receipt_ref.is_some());
            let receipt_digest = refused.receipt_ref.as_deref().unwrap().rsplit('/').next().unwrap();
            let receipt: WrapperReceipt = serde_json::from_slice(
                &fs::read(casita_options.receipt_dir.join(format!("{receipt_digest}{RECEIPT_SUFFIX}"))).unwrap(),
            )
            .unwrap();
            assert_eq!(receipt.input.disposition, WrapperDisposition::Rejected);
            assert_eq!(receipt.input.reason_codes, vec![CASITA_ROOT_MISSING.to_string()]);
            assert!(!receipt.input.compiler_executed);
            assert!(!receipt.input.artifact_commit_complete);
            let compiler = compiler_path.into_os_string();
            assert_eq!(
                finish_client_response(&casita_policy, &compiler, &request, refused).unwrap(),
                EXIT_PROTOCOL_FAILURE,
            );
            assert!(!output_path.exists(), "FailOpen must never execute cp after Casita payload integrity failure");
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct LatencySummary {
        median_micros: u128,
        p95_micros: u128,
    }

    fn latency_summary(samples: &[u128]) -> Option<LatencySummary> {
        const P95_PERCENT: usize = 95;
        const PERCENT_SCALE: usize = 100;
        let mut ordered = samples.to_vec();
        ordered.sort_unstable();
        let median_micros = ordered.get(ordered.len().checked_div(2)?)?;
        let rank = ordered
            .len()
            .checked_mul(P95_PERCENT)?
            .checked_add(PERCENT_SCALE.checked_sub(1)?)?
            .checked_div(PERCENT_SCALE)?;
        let p95_index = rank.checked_sub(1)?;
        let p95_micros = ordered.get(p95_index)?;
        Some(LatencySummary {
            median_micros: *median_micros,
            p95_micros: *p95_micros,
        })
    }

    fn emit_benchmark_metric(
        workload: &str,
        samples: &[u128],
        summary: LatencySummary,
        artifact_bytes: u64,
        concurrency: u32,
        timeout_millis: u64,
    ) {
        assert!(!workload.is_empty());
        assert!(!samples.is_empty());
        eprintln!(
            "daemon-wrapper-benchmark-v1:workload={workload}:samples={}:concurrency={concurrency}:artifact_bytes={artifact_bytes}:timeout_ms={timeout_millis}:median_us={}:p95_us={}",
            samples.len(),
            summary.median_micros,
            summary.p95_micros,
        );
    }

    #[test]
    fn latency_summary_handles_bounded_samples_and_empty_input() {
        const SAMPLES: &[u128] = &[10, 40, 20, 50, 30];
        const EXPECTED_MEDIAN_MICROS: u128 = 30;
        const EXPECTED_P95_MICROS: u128 = 50;
        let summary = latency_summary(SAMPLES).unwrap();
        assert_eq!(summary.median_micros, EXPECTED_MEDIAN_MICROS);
        assert_eq!(summary.p95_micros, EXPECTED_P95_MICROS);
        assert_eq!(latency_summary(&[]), None);
    }

    #[test]
    fn daemon_publish_records_early_cutoff_sidecar_and_abi_frontier_for_real_rustc() {
        const ARTIFACT_LIMIT_BYTES: u64 = 64 * 1024 * 1024;
        const STREAM_LIMIT_BYTES: u64 = 65_536;
        const ELAPSED_LIMIT_MILLIS: u64 = 15_000;

        let root = tempfile::tempdir().unwrap();
        let dep_src = root.path().join("dep.rs");
        let app_src = root.path().join("app.rs");
        let dep_out = root.path().join("dep-out");
        let app_out = root.path().join("app-out");
        fs::create_dir_all(&dep_out).unwrap();
        fs::create_dir_all(&app_out).unwrap();

        let rustc_bin = find_test_executable("rustc");
        let rustc_sysroot = rustc_bin.parent().unwrap().parent().unwrap().to_path_buf();
        let rustc_path = fs::canonicalize(&rustc_bin).unwrap();
        let shim_src = root.path().join("sandbox_shim.rs");
        let env_sandbox_path = root.path().join("sandbox-shim");
        fs::write(
            &shim_src,
            "fn main() { let a: Vec<String> = std::env::args().collect(); assert_eq!(a[1], \"--\"); let s = std::process::Command::new(&a[2]).args(&a[3..]).status().unwrap(); std::process::exit(s.code().unwrap_or(1)); }\n",
        )
        .unwrap();
        let shim_status = Command::new(&rustc_bin)
            .args(["-o", env_sandbox_path.to_str().unwrap(), shim_src.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(shim_status.success());

        fs::write(&dep_src, "pub fn answer() -> i32 { 42 }\n").unwrap();
        let dep_status = Command::new(&rustc_bin)
            .args([
                "--crate-name",
                "dep",
                "--crate-type",
                "rlib",
                "--emit=metadata,link",
                "--out-dir",
                dep_out.to_str().unwrap(),
                dep_src.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(dep_status.success());

        let dep_rmeta = dep_out.join("libdep.rmeta");
        assert!(dep_rmeta.is_file());
        fs::write(&app_src, "pub fn main_val() -> i32 { dep::answer() }\n").unwrap();

        let app_rmeta = app_out.join("libapp.rmeta");
        let arguments = vec![
            "--sysroot".to_string(),
            rustc_sysroot.display().to_string(),
            "--crate-name".to_string(),
            "app".to_string(),
            "--crate-type".to_string(),
            "rlib".to_string(),
            "--emit=metadata".to_string(),
            "--extern".to_string(),
            format!("dep={}", dep_rmeta.display()),
            format!("--out-dir={}", app_out.display()),
            app_src.display().to_string(),
        ];

        let compiler_digest =
            hash_file_bounded(&rustc_path, crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES).unwrap();
        let sandbox_digest =
            hash_file_bounded(&env_sandbox_path, crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES).unwrap();
        let source_digest = hash_file_bounded(&app_src, ARTIFACT_LIMIT_BYTES).unwrap();
        let dep_rmeta_digest = hash_file_bounded(&dep_rmeta, ARTIFACT_LIMIT_BYTES).unwrap();

        let action = crunch_rust_cache_core::canonical_rust_action(crunch_rust_cache_core::RustUnitActionInput {
            unit_id: "unit-early-cutoff-daemon-app".to_string(),
            package_id: "app-0.1.0".to_string(),
            crate_name: "app".to_string(),
            target_kind: "lib".to_string(),
            execution_kind: "target".to_string(),
            host_triple: early_cutoff::default_host_target_triple().to_string(),
            target_triple: early_cutoff::default_host_target_triple().to_string(),
            profile: "test".to_string(),
            mode: "build".to_string(),
            features: Vec::new(),
            source_digest_blake3: source_digest.clone(),
            compiler_digest_blake3: compiler_digest.clone(),
            compiler_version_digest_blake3: compiler_digest.clone(),
            toolchain_closure_digest_blake3: compiler_digest.clone(),
            execution_platform_digest_blake3: compiler_digest.clone(),
            semantic_arguments: vec![crunch_rust_cache_core::RustSemanticArgument {
                value: "--crate-type=rlib".to_string(),
                contains_absolute_path: false,
                absolute_paths_classified: false,
            }],
            admitted_environment: BTreeMap::new(),
            dependency_artifacts: vec![crunch_rust_cache_core::RustArtifactIdentity {
                role: "rmeta".to_string(),
                name: "dep".to_string(),
                digest_blake3: dep_rmeta_digest.clone(),
            }],
            host_artifacts: Vec::new(),
            build_script_facts: Vec::new(),
            native_link_facts: Vec::new(),
            compiler_policy_digest_blake3: sandbox_digest.clone(),
        })
        .unwrap();

        let root_text = root.path().to_str().unwrap().to_string();
        let rustc_dir_text = rustc_path.parent().unwrap().to_str().unwrap().to_string();
        let mut readable_roots = vec![root_text.clone(), rustc_dir_text];
        readable_roots.sort();
        readable_roots.dedup();
        let limits = crunch_rust_cache_core::wrapper::WrapperResourceLimits {
            elapsed_millis: ELAPSED_LIMIT_MILLIS,
            stdout_bytes: STREAM_LIMIT_BYTES,
            stderr_bytes: STREAM_LIMIT_BYTES,
            artifact_bytes: ARTIFACT_LIMIT_BYTES,
        };
        let effects = crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
            filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
            network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
            clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
        };
        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "early-cutoff-daemon-test-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::LocalReadWrite,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots: readable_roots.clone(),
            writable_roots: vec![root_text.clone()],
            allowed_environment: Vec::new(),
            effects: effects.clone(),
            limits: limits.clone(),
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: env_sandbox_path.display().to_string(),
            sandbox_program_blake3: sandbox_digest,
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: true,
            local_writes_enabled: true,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: false,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: false,
            synthesize_cargo_contracts: false,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();

        let output_contracts = vec![WrapperOutputContract {
            staged_relative_path: "libapp.rmeta".to_string(),
            destination_path: app_rmeta.display().to_string(),
            kind: WrapperArtifactKind::File,
            max_bytes: ARTIFACT_LIMIT_BYTES,
            executable: false,
        }];
        let declared_inputs = vec![
            DeclaredInput {
                role: "compiler".to_string(),
                path: rustc_path.display().to_string(),
                kind: DeclaredInputKind::File,
                digest_blake3: compiler_digest.clone(),
            },
            DeclaredInput {
                role: "extern".to_string(),
                path: dep_rmeta.display().to_string(),
                kind: DeclaredInputKind::File,
                digest_blake3: dep_rmeta_digest,
            },
            DeclaredInput {
                role: "source".to_string(),
                path: app_src.display().to_string(),
                kind: DeclaredInputKind::File,
                digest_blake3: source_digest,
            },
            DeclaredInput {
                role: "sysroot".to_string(),
                path: rustc_path.display().to_string(),
                kind: DeclaredInputKind::File,
                digest_blake3: compiler_digest,
            },
        ];
        let arguments_blake3 = arguments_identity_blake3(&arguments).unwrap();
        let action =
            canonical_wrapper_action(action.input, &arguments_blake3, &declared_inputs, &output_contracts).unwrap();
        let manifest_path = root.path().join("manifest.json");
        let manifest = seal_wrapper_manifest(WrapperInvocationManifestInput {
            policy_id: policy.policy_id.clone(),
            action: action.clone(),
            real_compiler_path: rustc_path.display().to_string(),
            arguments_blake3,
            environment_blake3: environment_identity_blake3(&BTreeMap::new()).unwrap(),
            working_directory: root_text.clone(),
            readable_roots,
            writable_roots: vec![root_text.clone()],
            declared_inputs,
            output_contracts: output_contracts.clone(),
            effects,
            limits,
        })
        .unwrap();
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

        let request = seal_wrapper_request(WrapperRequestInput {
            manifest_path: Some(manifest_path.display().to_string()),
            expected_manifest_ref: Some(manifest.manifest_ref.clone()),
            real_compiler_path: rustc_path.display().to_string(),
            arguments,
            admitted_environment: BTreeMap::new(),
            working_directory: root_text,
            output_contracts,
        })
        .unwrap();

        let options = DaemonOptions {
            policy_path: write_policy_fixture(root.path(), &policy),
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };

        let context = open_daemon_context(&options).unwrap();
        let compiled = handle_request(&context, &request).unwrap();
        assert_eq!(compiled.disposition, WrapperDisposition::Compiled, "{compiled:?}");
        assert_eq!(compiled.compiler_status, 0, "rustc stderr: {}", String::from_utf8_lossy(&compiled.stderr));
        assert!(app_rmeta.is_file());

        // Verify both the unit ABI cutoff sidecar AND the RustCache ABI frontier were recorded!
        let action_hex = early_cutoff::action_digest_hex_from_ref(&action.action_ref).unwrap();
        let sidecar_path = early_cutoff::unit_abi_cutoff_sidecar_path(&options.receipt_dir, action_hex).unwrap();
        let sidecar = early_cutoff::read_unit_abi_cutoff_sidecar_bounded(&sidecar_path).unwrap();
        assert_eq!(sidecar.published_abi_cutoff.as_ref().map(|d| d.crate_name.as_str()), Some("app"));
        assert!(matches!(sidecar.downstream_outcome, early_cutoff::WrapperEarlyCutoffOutcome::RecordedInitial {
            dependency_count: 1,
            ..
        }));

        let frontier = context.cache.lookup_abi_frontier(action_hex).unwrap().expect("frontier persisted");
        assert_eq!(frontier.dependencies.len(), 1);
        assert_eq!(frontier.dependencies[0].extern_name, "dep");
        assert_eq!(frontier.dependencies[0].crate_name, "dep");

        // Second invocation reuses local castore result cleanly with unchanged wire schema.
        fs::remove_file(&app_rmeta).unwrap();
        let reused = handle_request(&context, &request).unwrap();
        assert_eq!(reused.disposition, WrapperDisposition::LocalHit);
        assert!(app_rmeta.is_file());
    }

    struct EarlyCutoffDaemonHarness {
        root: tempfile::TempDir,
        rustc_bin: PathBuf,
        rustc_sysroot: PathBuf,
        rustc_path: PathBuf,
        compiler_digest: String,
        sandbox_digest: String,
        counter_path: PathBuf,
        policy: WrapperDaemonPolicy,
        options: DaemonOptions,
        context: DaemonContext,
        manifest_seq: u32,
    }

    struct DownstreamBuildSpec<'a> {
        crate_name: &'a str,
        crate_type: &'a str,
        target_kind: &'a str,
        emit: &'a str,
        extra_args: &'a [&'a str],
        src_path: &'a Path,
        dep_extern_path: &'a Path,
        out_dir: &'a Path,
        output_filename: &'a str,
        executable: bool,
    }

    impl EarlyCutoffDaemonHarness {
        const ARTIFACT_LIMIT_BYTES: u64 = 64 * 1024 * 1024;
        const STREAM_LIMIT_BYTES: u64 = 65_536;
        const ELAPSED_LIMIT_MILLIS: u64 = 30_000;

        fn new(policy_id: &str) -> Self {
            let root = tempfile::tempdir().unwrap();
            let rustc_bin = find_test_executable("rustc");
            let rustc_sysroot = rustc_bin.parent().unwrap().parent().unwrap().to_path_buf();
            let rustc_path = fs::canonicalize(&rustc_bin).unwrap();
            let counter_path = root.path().join("rustc-invocations.log");

            let shim_src = root.path().join("counting_sandbox_shim.rs");
            let shim_bin = root.path().join("counting-sandbox-shim");
            let shim_code = format!(
                concat!(
                    "use std::fs::OpenOptions;\n",
                    "use std::io::Write as _;\n",
                    "fn main() {{\n",
                    "    let args: Vec<String> = std::env::args().collect();\n",
                    "    assert_eq!(args[1], \"--\");\n",
                    "    let mut f = OpenOptions::new().create(true).append(true).open({:?}).unwrap();\n",
                    "    f.write_all(b\"1\\n\").unwrap();\n",
                    "    f.sync_all().unwrap();\n",
                    "    let status = std::process::Command::new(&args[2]).args(&args[3..]).status().unwrap();\n",
                    "    std::process::exit(status.code().unwrap_or(1));\n",
                    "}}\n",
                ),
                counter_path.display().to_string(),
            );
            fs::write(&shim_src, shim_code).unwrap();
            let shim_status = Command::new(&rustc_bin)
                .args(["-o", shim_bin.to_str().unwrap(), shim_src.to_str().unwrap()])
                .status()
                .unwrap();
            assert!(shim_status.success());

            let compiler_digest =
                hash_file_bounded(&rustc_path, crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES).unwrap();
            let sandbox_digest =
                hash_file_bounded(&shim_bin, crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES).unwrap();

            let root_text = root.path().to_str().unwrap().to_string();
            let rustc_dir_text = rustc_path.parent().unwrap().to_str().unwrap().to_string();
            let mut readable_roots = vec![root_text.clone(), rustc_dir_text];
            readable_roots.sort();
            readable_roots.dedup();

            let limits = crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: Self::ELAPSED_LIMIT_MILLIS,
                stdout_bytes: Self::STREAM_LIMIT_BYTES,
                stderr_bytes: Self::STREAM_LIMIT_BYTES,
                artifact_bytes: Self::ARTIFACT_LIMIT_BYTES,
            };
            let effects = crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            };
            let policy = WrapperDaemonPolicy {
                schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
                policy_id: policy_id.to_string(),
                cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::LocalReadWrite,
                failure_mode: WrapperFailureMode::FailClosed,
                socket_path: root.path().join("daemon.sock").display().to_string(),
                allowed_peer_uids: vec![unsafe { libc::geteuid() }],
                readable_roots,
                writable_roots: vec![root_text],
                allowed_environment: vec!["PATH".to_string()],
                effects,
                limits,
                max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
                max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
                max_concurrency: 1,
                sandbox_program: shim_bin.display().to_string(),
                sandbox_program_blake3: sandbox_digest.clone(),
                result_sources: Vec::new(),
                shared_trust_policy: None,
                publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                    enabled: false,
                    source_id: None,
                    signer_name: None,
                    signing_key_path: None,
                },
                local_reads_enabled: true,
                local_writes_enabled: true,
                shared_reads_enabled: false,
                shared_writes_enabled: false,
                redact_environment_values: true,
                canonical_remap_enabled: false,
                entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
                canonicalize_ar_outputs: false,
                canonicalize_archive_outputs: false,
                canonicalize_elf_outputs: false,
                replace_existing_outputs: false,
                synthesize_cargo_contracts: false,
                allow_cc_client_publish_multi_uid: false,
            };
            validate_wrapper_policy(&policy).unwrap();

            let options = DaemonOptions {
                policy_path: write_policy_fixture(root.path(), &policy),
                state_dir: root.path().join("state"),
                backend: crunch_store::StoreBackend::Snix,
                store_output_dir: root.path().join("store"),
                receipt_dir: root.path().join("receipts"),
                run_once: true,
            };
            let context = open_daemon_context(&options).unwrap();
            Self {
                root,
                rustc_bin,
                rustc_sysroot,
                rustc_path,
                compiler_digest,
                sandbox_digest,
                counter_path,
                policy,
                options,
                context,
                manifest_seq: 0,
            }
        }

        fn compile_upstream_dep(&self, dep_src: &Path, dep_out: &Path, codegen_units: u32) -> (PathBuf, PathBuf) {
            fs::create_dir_all(dep_out).unwrap();
            let output = Command::new(&self.rustc_bin)
                .args([
                    "--crate-name",
                    "dep",
                    "--crate-type",
                    "rlib",
                    "--emit=metadata,link",
                    "-C",
                    &format!("codegen-units={codegen_units}"),
                    "--out-dir",
                    dep_out.to_str().unwrap(),
                    dep_src.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "upstream dep compile failed:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let rmeta = dep_out.join("libdep.rmeta");
            let rlib = dep_out.join("libdep.rlib");
            assert!(rmeta.is_file());
            assert!(rlib.is_file());
            (rmeta, rlib)
        }

        fn rustc_invocation_count(&self) -> usize {
            match fs::read_to_string(&self.counter_path) {
                Ok(text) => text.lines().count(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
                Err(error) => panic!("read counter log failed: {error}"),
            }
        }

        fn build_request_and_manifest(
            &mut self,
            spec: &DownstreamBuildSpec<'_>,
        ) -> (WrapperInvocationManifest, WrapperRequest) {
            fs::create_dir_all(spec.out_dir).unwrap();
            let destination = spec.out_dir.join(spec.output_filename);
            let mut arguments = vec![
                "--sysroot".to_string(),
                self.rustc_sysroot.display().to_string(),
                "--crate-name".to_string(),
                spec.crate_name.to_string(),
                "--crate-type".to_string(),
                spec.crate_type.to_string(),
                format!("--emit={}", spec.emit),
                "--extern".to_string(),
                format!("dep={}", spec.dep_extern_path.display()),
                format!("--out-dir={}", spec.out_dir.display()),
            ];
            for extra in spec.extra_args {
                arguments.push((*extra).to_string());
            }
            arguments.push(spec.src_path.display().to_string());

            let source_digest = hash_file_bounded(spec.src_path, Self::ARTIFACT_LIMIT_BYTES).unwrap();
            let dep_digest = hash_file_bounded(spec.dep_extern_path, Self::ARTIFACT_LIMIT_BYTES).unwrap();
            let admitted_environment =
                BTreeMap::from([("PATH".to_string(), std::env::var("PATH").unwrap_or_default())]);

            let mut semantic_arguments = vec![
                crunch_rust_cache_core::RustSemanticArgument {
                    value: format!("--crate-type={}", spec.crate_type),
                    contains_absolute_path: false,
                    absolute_paths_classified: false,
                },
                crunch_rust_cache_core::RustSemanticArgument {
                    value: format!("--emit={}", spec.emit),
                    contains_absolute_path: false,
                    absolute_paths_classified: false,
                },
            ];
            for extra in spec.extra_args {
                semantic_arguments.push(crunch_rust_cache_core::RustSemanticArgument {
                    value: (*extra).to_string(),
                    contains_absolute_path: false,
                    absolute_paths_classified: false,
                });
            }

            let action = crunch_rust_cache_core::canonical_rust_action(crunch_rust_cache_core::RustUnitActionInput {
                unit_id: format!("unit-e2e-{}", spec.crate_name),
                package_id: format!("{}-0.1.0", spec.crate_name),
                crate_name: spec.crate_name.to_string(),
                target_kind: spec.target_kind.to_string(),
                execution_kind: "target".to_string(),
                host_triple: early_cutoff::default_host_target_triple().to_string(),
                target_triple: early_cutoff::default_host_target_triple().to_string(),
                profile: "test".to_string(),
                mode: "build".to_string(),
                features: Vec::new(),
                source_digest_blake3: source_digest.clone(),
                compiler_digest_blake3: self.compiler_digest.clone(),
                compiler_version_digest_blake3: self.compiler_digest.clone(),
                toolchain_closure_digest_blake3: self.compiler_digest.clone(),
                execution_platform_digest_blake3: self.compiler_digest.clone(),
                semantic_arguments,
                admitted_environment: admitted_environment.clone(),
                dependency_artifacts: vec![crunch_rust_cache_core::RustArtifactIdentity {
                    role: "rlib".to_string(),
                    name: "dep".to_string(),
                    digest_blake3: dep_digest.clone(),
                }],
                host_artifacts: Vec::new(),
                build_script_facts: Vec::new(),
                native_link_facts: Vec::new(),
                compiler_policy_digest_blake3: self.sandbox_digest.clone(),
            })
            .unwrap();

            let output_contracts = vec![WrapperOutputContract {
                staged_relative_path: spec.output_filename.to_string(),
                destination_path: destination.display().to_string(),
                kind: WrapperArtifactKind::File,
                max_bytes: Self::ARTIFACT_LIMIT_BYTES,
                executable: spec.executable,
            }];
            let declared_inputs = vec![
                DeclaredInput {
                    role: "compiler".to_string(),
                    path: self.rustc_path.display().to_string(),
                    kind: DeclaredInputKind::File,
                    digest_blake3: self.compiler_digest.clone(),
                },
                DeclaredInput {
                    role: "extern".to_string(),
                    path: spec.dep_extern_path.display().to_string(),
                    kind: DeclaredInputKind::File,
                    digest_blake3: dep_digest,
                },
                DeclaredInput {
                    role: "source".to_string(),
                    path: spec.src_path.display().to_string(),
                    kind: DeclaredInputKind::File,
                    digest_blake3: source_digest,
                },
                DeclaredInput {
                    role: "sysroot".to_string(),
                    path: self.rustc_path.display().to_string(),
                    kind: DeclaredInputKind::File,
                    digest_blake3: self.compiler_digest.clone(),
                },
            ];
            let arguments_blake3 = arguments_identity_blake3(&arguments).unwrap();
            let action =
                canonical_wrapper_action(action.input, &arguments_blake3, &declared_inputs, &output_contracts).unwrap();

            self.manifest_seq += 1;
            let manifest_path = self.root.path().join(format!("manifest-{}.json", self.manifest_seq));
            let root_text = self.root.path().to_str().unwrap().to_string();
            let manifest = seal_wrapper_manifest(WrapperInvocationManifestInput {
                policy_id: self.policy.policy_id.clone(),
                action,
                real_compiler_path: self.rustc_path.display().to_string(),
                arguments_blake3,
                environment_blake3: environment_identity_blake3(&admitted_environment).unwrap(),
                working_directory: root_text.clone(),
                readable_roots: self.policy.readable_roots.clone(),
                writable_roots: self.policy.writable_roots.clone(),
                declared_inputs,
                output_contracts: output_contracts.clone(),
                effects: self.policy.effects.clone(),
                limits: self.policy.limits.clone(),
            })
            .unwrap();
            fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

            let request = seal_wrapper_request(WrapperRequestInput {
                manifest_path: Some(manifest_path.display().to_string()),
                expected_manifest_ref: Some(manifest.manifest_ref.clone()),
                real_compiler_path: self.rustc_path.display().to_string(),
                arguments,
                admitted_environment,
                working_directory: root_text,
                output_contracts,
            })
            .unwrap();
            (manifest, request)
        }

        fn load_receipt(&self, receipt_ref: &str) -> WrapperReceipt {
            let digest = receipt_ref.rsplit('/').next().unwrap();
            let path = self.options.receipt_dir.join(format!("{digest}{RECEIPT_SUFFIX}"));
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
        }
    }

    #[test]
    fn early_cutoff_skip_compile_hit_reuses_downstream_rlib_with_zero_rustc_invocations() {
        let mut harness = EarlyCutoffDaemonHarness::new("early-cutoff-skip-compile-v1");
        let dep_src = harness.root.path().join("dep.rs");
        let mid_src = harness.root.path().join("mid.rs");
        let dep_out_v1 = harness.root.path().join("dep-v1");
        let dep_out_v2 = harness.root.path().join("dep-v2");
        let mid_out = harness.root.path().join("mid-out");

        // Two modules ensure `-C codegen-units=1` vs `-C codegen-units=4` emits
        // distinct `.rlib` object archive bytes while real `rustc` produces a
        // 100% byte-identical `.rmeta` public ABI file.
        fs::write(
            &dep_src,
            concat!(
                "mod a { pub fn f(x: i32) -> i32 { x.wrapping_mul(3) } }\n",
                "mod b { pub fn g(x: i32) -> i32 { x.wrapping_add(7) } }\n",
                "pub fn compute(x: i32) -> i32 { a::f(x) + b::g(x) }\n",
            ),
        )
        .unwrap();
        fs::write(&mid_src, "pub fn mid_compute(x: i32) -> i32 { dep::compute(x) + 1 }\n").unwrap();

        let (dep_rmeta_v1, dep_rlib_v1) = harness.compile_upstream_dep(&dep_src, &dep_out_v1, 1);
        let (dep_rmeta_v2, dep_rlib_v2) = harness.compile_upstream_dep(&dep_src, &dep_out_v2, 4);

        let rmeta_v1_digest = hash_file_bounded(&dep_rmeta_v1, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap();
        let rmeta_v2_digest = hash_file_bounded(&dep_rmeta_v2, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap();
        let rlib_v1_digest = hash_file_bounded(&dep_rlib_v1, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap();
        let rlib_v2_digest = hash_file_bounded(&dep_rlib_v2, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap();
        assert_eq!(rmeta_v1_digest, rmeta_v2_digest, "real rustc .rmeta must stay byte-identical across CGU split");
        assert_ne!(rlib_v1_digest, rlib_v2_digest, "real rustc .rlib body must differ across CGU split");

        // 1. Cold compile downstream `mid` (`--crate-type lib --emit=link`) against dep v1.
        let (manifest_v1, req_v1) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "mid",
            crate_type: "lib",
            target_kind: "lib",
            emit: "link",
            extra_args: &[],
            src_path: &mid_src,
            dep_extern_path: &dep_rlib_v1,
            out_dir: &mid_out,
            output_filename: "libmid.rlib",
            executable: false,
        });
        let resp_v1 = handle_request(&harness.context, &req_v1).unwrap();
        assert_eq!(resp_v1.disposition, WrapperDisposition::Compiled, "{resp_v1:?}");
        assert_eq!(resp_v1.compiler_status, 0, "{}", String::from_utf8_lossy(&resp_v1.stderr));
        assert_eq!(harness.rustc_invocation_count(), 1);
        let mid_rlib = mid_out.join("libmid.rlib");
        let compiled_mid_bytes = fs::read(&mid_rlib).unwrap();
        assert!(!compiled_mid_bytes.is_empty());

        // 2. Rebuild downstream `mid` against dep v2 (changed `.rlib` -> NEW primary `action_ref` ->
        //    primary cache MISS, identical `.rmeta` -> verified early-cutoff LocalHit!).
        fs::remove_file(&mid_rlib).unwrap();
        let (manifest_v2, req_v2) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "mid",
            crate_type: "lib",
            target_kind: "lib",
            emit: "link",
            extra_args: &[],
            src_path: &mid_src,
            dep_extern_path: &dep_rlib_v2,
            out_dir: &mid_out,
            output_filename: "libmid.rlib",
            executable: false,
        });
        assert_ne!(
            manifest_v1.input.action.action_ref, manifest_v2.input.action.action_ref,
            "changed upstream .rlib MUST produce a distinct primary action_ref"
        );

        let resp_v2 = handle_request(&harness.context, &req_v2).unwrap();
        assert_eq!(resp_v2.disposition, WrapperDisposition::LocalHit, "{resp_v2:?}");
        assert_eq!(resp_v2.compiler_status, 0);
        assert_eq!(resp_v2.reason_codes, vec![early_cutoff::LOCAL_CACHE_ABI_EARLY_CUTOFF_HIT_REASON.to_string()]);
        assert_eq!(harness.rustc_invocation_count(), 1, "early-cutoff LocalHit MUST NOT spawn rustc!");
        assert_eq!(fs::read(&mid_rlib).unwrap(), compiled_mid_bytes, "restored libmid.rlib must be byte-identical");

        let receipt_v2 = harness.load_receipt(resp_v2.receipt_ref.as_deref().unwrap());
        assert_eq!(receipt_v2.input.disposition, WrapperDisposition::LocalHit);
        assert!(!receipt_v2.input.compiler_executed);
        assert!(receipt_v2.input.artifact_commit_complete);

        let action_v2_hex = early_cutoff::action_digest_hex_from_ref(&manifest_v2.input.action.action_ref).unwrap();
        let sidecar_v2_path =
            early_cutoff::unit_abi_cutoff_sidecar_path(&harness.options.receipt_dir, action_v2_hex).unwrap();
        let sidecar_v2 = early_cutoff::read_unit_abi_cutoff_sidecar_bounded(&sidecar_v2_path).unwrap();
        assert!(matches!(sidecar_v2.downstream_outcome, early_cutoff::WrapperEarlyCutoffOutcome::ReuseDownstream {
            unchanged_abi_dependencies: 1,
            rlib_body_changed_count: 1,
            ..
        }));
        let frontier_v2 = harness.context.cache.lookup_abi_frontier(action_v2_hex).unwrap().unwrap();
        assert_eq!(frontier_v2.dependencies.len(), 1);
        assert_eq!(frontier_v2.dependencies[0].extern_name, "dep");

        // 3. Also verify metadata-only downstream (`--crate-type rlib --emit=metadata`) reuses cached
        //    `.rmeta` with zero `rustc` invocations when upstream `.rlib` changes.
        let mid_meta_out = harness.root.path().join("mid-meta-out");
        let (_meta_m1, meta_req_v1) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "mid_meta",
            crate_type: "rlib",
            target_kind: "lib",
            emit: "metadata",
            extra_args: &[],
            src_path: &mid_src,
            dep_extern_path: &dep_rlib_v1,
            out_dir: &mid_meta_out,
            output_filename: "libmid_meta.rmeta",
            executable: false,
        });
        let meta_resp_v1 = handle_request(&harness.context, &meta_req_v1).unwrap();
        assert_eq!(meta_resp_v1.disposition, WrapperDisposition::Compiled);
        assert_eq!(harness.rustc_invocation_count(), 2);
        let mid_meta_path = mid_meta_out.join("libmid_meta.rmeta");
        let mid_meta_bytes = fs::read(&mid_meta_path).unwrap();

        fs::remove_file(&mid_meta_path).unwrap();
        let (_meta_m2, meta_req_v2) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "mid_meta",
            crate_type: "rlib",
            target_kind: "lib",
            emit: "metadata",
            extra_args: &[],
            src_path: &mid_src,
            dep_extern_path: &dep_rlib_v2,
            out_dir: &mid_meta_out,
            output_filename: "libmid_meta.rmeta",
            executable: false,
        });
        let meta_resp_v2 = handle_request(&harness.context, &meta_req_v2).unwrap();
        assert_eq!(meta_resp_v2.disposition, WrapperDisposition::LocalHit);
        assert_eq!(harness.rustc_invocation_count(), 2, "metadata-only early-cutoff hit MUST NOT spawn rustc");
        assert_eq!(fs::read(&mid_meta_path).unwrap(), mid_meta_bytes);
    }

    #[test]
    fn early_cutoff_fails_closed_on_public_rmeta_change() {
        let mut harness = EarlyCutoffDaemonHarness::new("early-cutoff-public-change-v1");
        let dep_src = harness.root.path().join("dep.rs");
        let mid_src = harness.root.path().join("mid.rs");
        let dep_out_v1 = harness.root.path().join("dep-v1");
        let dep_out_v2 = harness.root.path().join("dep-v2");
        let mid_out = harness.root.path().join("mid-out");

        fs::write(&dep_src, "pub fn compute(x: i32) -> i32 { x + 1 }\n").unwrap();
        fs::write(&mid_src, "pub fn mid_compute(x: i32) -> i32 { dep::compute(x) }\n").unwrap();

        let (dep_rmeta_v1, dep_rlib_v1) = harness.compile_upstream_dep(&dep_src, &dep_out_v1, 1);

        let (_m1, req_v1) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "mid",
            crate_type: "lib",
            target_kind: "lib",
            emit: "link",
            extra_args: &[],
            src_path: &mid_src,
            dep_extern_path: &dep_rlib_v1,
            out_dir: &mid_out,
            output_filename: "libmid.rlib",
            executable: false,
        });
        let resp_v1 = handle_request(&harness.context, &req_v1).unwrap();
        assert_eq!(resp_v1.disposition, WrapperDisposition::Compiled);
        assert_eq!(harness.rustc_invocation_count(), 1);

        // Edit upstream `dep` public API (adding a public function changes `.rmeta`).
        fs::write(&dep_src, "pub fn compute(x: i32) -> i32 { x + 1 }\npub fn extra_public_api() -> i32 { 99 }\n")
            .unwrap();
        let (dep_rmeta_v2, dep_rlib_v2) = harness.compile_upstream_dep(&dep_src, &dep_out_v2, 1);
        assert_ne!(
            hash_file_bounded(&dep_rmeta_v1, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap(),
            hash_file_bounded(&dep_rmeta_v2, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap(),
            "public API edit MUST change .rmeta"
        );

        fs::remove_file(mid_out.join("libmid.rlib")).unwrap();
        let (_m2, req_v2) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "mid",
            crate_type: "lib",
            target_kind: "lib",
            emit: "link",
            extra_args: &[],
            src_path: &mid_src,
            dep_extern_path: &dep_rlib_v2,
            out_dir: &mid_out,
            output_filename: "libmid.rlib",
            executable: false,
        });
        let resp_v2 = handle_request(&harness.context, &req_v2).unwrap();
        assert_eq!(resp_v2.disposition, WrapperDisposition::Compiled, "public .rmeta change MUST miss and recompile");
        assert_eq!(resp_v2.compiler_status, 0);
        assert_eq!(harness.rustc_invocation_count(), 2);
    }

    #[test]
    fn early_cutoff_fails_closed_for_linking_bin_and_lto_builds() {
        let mut harness = EarlyCutoffDaemonHarness::new("early-cutoff-soundness-fail-closed-v1");
        let dep_src = harness.root.path().join("dep.rs");
        let bin_src = harness.root.path().join("app_bin.rs");
        let lto_src = harness.root.path().join("lto_lib.rs");
        let dep_out_v1 = harness.root.path().join("dep-v1");
        let dep_out_v2 = harness.root.path().join("dep-v2");
        let bin_out = harness.root.path().join("bin-out");
        let lto_out = harness.root.path().join("lto-out");

        fs::write(
            &dep_src,
            concat!(
                "mod a { pub fn f(x: i32) -> i32 { x.wrapping_mul(3) } }\n",
                "mod b { pub fn g(x: i32) -> i32 { x.wrapping_add(7) } }\n",
                "pub fn compute(x: i32) -> i32 { a::f(x) + b::g(x) }\n",
            ),
        )
        .unwrap();
        fs::write(&bin_src, "fn main() { let _ = dep::compute(10); }\n").unwrap();
        fs::write(&lto_src, "pub fn wrap(x: i32) -> i32 { dep::compute(x) }\n").unwrap();

        let (dep_rmeta_v1, dep_rlib_v1) = harness.compile_upstream_dep(&dep_src, &dep_out_v1, 1);
        let (dep_rmeta_v2, dep_rlib_v2) = harness.compile_upstream_dep(&dep_src, &dep_out_v2, 4);
        assert_eq!(
            hash_file_bounded(&dep_rmeta_v1, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap(),
            hash_file_bounded(&dep_rmeta_v2, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap(),
        );
        assert_ne!(
            hash_file_bounded(&dep_rlib_v1, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap(),
            hash_file_bounded(&dep_rlib_v2, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap(),
        );

        // Subcase A: Linking binary (`--crate-type bin`) MUST NOT skip relinking when dep.rlib changes!
        let (_bin_m1, bin_req_v1) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "app_bin",
            crate_type: "bin",
            target_kind: "bin",
            emit: "link",
            extra_args: &[],
            src_path: &bin_src,
            dep_extern_path: &dep_rlib_v1,
            out_dir: &bin_out,
            output_filename: "app_bin",
            executable: true,
        });
        let bin_resp_v1 = handle_request(&harness.context, &bin_req_v1).unwrap();
        assert_eq!(bin_resp_v1.disposition, WrapperDisposition::Compiled, "{bin_resp_v1:?}");
        assert_eq!(bin_resp_v1.compiler_status, 0, "{}", String::from_utf8_lossy(&bin_resp_v1.stderr));
        assert_eq!(harness.rustc_invocation_count(), 1);
        assert!(
            !harness.options.state_dir.join(early_cutoff::ABI_CUTOFF_INDEX_DIRECTORY).exists(),
            "linking bin crate must NEVER write an abi-cutoff-index entry"
        );

        fs::remove_file(bin_out.join("app_bin")).unwrap();
        let (_bin_m2, bin_req_v2) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "app_bin",
            crate_type: "bin",
            target_kind: "bin",
            emit: "link",
            extra_args: &[],
            src_path: &bin_src,
            dep_extern_path: &dep_rlib_v2,
            out_dir: &bin_out,
            output_filename: "app_bin",
            executable: true,
        });
        let bin_resp_v2 = handle_request(&harness.context, &bin_req_v2).unwrap();
        assert_eq!(bin_resp_v2.disposition, WrapperDisposition::Compiled, "bin MUST relink when dep.rlib changes");
        assert_eq!(bin_resp_v2.compiler_status, 0);
        assert_eq!(harness.rustc_invocation_count(), 2);

        // Subcase B: LTO build (`-C lto=thin`) MUST NOT skip compilation when dep.rlib changes!
        let (_lto_m1, lto_req_v1) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "lto_lib",
            crate_type: "rlib",
            target_kind: "lib",
            emit: "link",
            extra_args: &["-C", "lto=thin"],
            src_path: &lto_src,
            dep_extern_path: &dep_rlib_v1,
            out_dir: &lto_out,
            output_filename: "liblto_lib.rlib",
            executable: false,
        });
        let lto_resp_v1 = handle_request(&harness.context, &lto_req_v1).unwrap();
        assert_eq!(lto_resp_v1.disposition, WrapperDisposition::Compiled);
        assert_eq!(lto_resp_v1.compiler_status, 0);
        assert_eq!(harness.rustc_invocation_count(), 3);
        assert!(
            !harness.options.state_dir.join(early_cutoff::ABI_CUTOFF_INDEX_DIRECTORY).exists(),
            "LTO crate must NEVER write an abi-cutoff-index entry"
        );

        fs::remove_file(lto_out.join("liblto_lib.rlib")).unwrap();
        let (_lto_m2, lto_req_v2) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "lto_lib",
            crate_type: "rlib",
            target_kind: "lib",
            emit: "link",
            extra_args: &["-C", "lto=thin"],
            src_path: &lto_src,
            dep_extern_path: &dep_rlib_v2,
            out_dir: &lto_out,
            output_filename: "liblto_lib.rlib",
            executable: false,
        });
        let lto_resp_v2 = handle_request(&harness.context, &lto_req_v2).unwrap();
        assert_eq!(lto_resp_v2.disposition, WrapperDisposition::Compiled, "LTO build MUST recompile");
        assert_eq!(lto_resp_v2.compiler_status, 0);
        assert_eq!(harness.rustc_invocation_count(), 4);
    }

    #[test]
    fn early_cutoff_fails_closed_on_corrupt_oversize_and_mismatched_index_sidecar() {
        let verify_case = |case_name: &str, tamper: &dyn Fn(&Path, &early_cutoff::RecordedAbiCutoffIndexEntry)| {
            let mut harness = EarlyCutoffDaemonHarness::new(&format!("early-cutoff-corrupt-{case_name}-v1"));
            let dep_src = harness.root.path().join("dep.rs");
            let mid_src = harness.root.path().join("mid.rs");
            let dep_out_v1 = harness.root.path().join("dep-v1");
            let dep_out_v2 = harness.root.path().join("dep-v2");
            let mid_out = harness.root.path().join("mid-out");

            fs::write(
                &dep_src,
                concat!(
                    "mod a { pub fn f(x: i32) -> i32 { x.wrapping_mul(3) } }\n",
                    "mod b { pub fn g(x: i32) -> i32 { x.wrapping_add(7) } }\n",
                    "pub fn compute(x: i32) -> i32 { a::f(x) + b::g(x) }\n",
                ),
            )
            .unwrap();
            fs::write(&mid_src, "pub fn mid_compute(x: i32) -> i32 { dep::compute(x) }\n").unwrap();

            let (dep_rmeta_v1, dep_rlib_v1) = harness.compile_upstream_dep(&dep_src, &dep_out_v1, 1);
            let (dep_rmeta_v2, dep_rlib_v2) = harness.compile_upstream_dep(&dep_src, &dep_out_v2, 4);
            assert_eq!(
                hash_file_bounded(&dep_rmeta_v1, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap(),
                hash_file_bounded(&dep_rmeta_v2, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap(),
            );
            assert_ne!(
                hash_file_bounded(&dep_rlib_v1, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap(),
                hash_file_bounded(&dep_rlib_v2, EarlyCutoffDaemonHarness::ARTIFACT_LIMIT_BYTES).unwrap(),
            );

            let (m1, req_v1) = harness.build_request_and_manifest(&DownstreamBuildSpec {
                crate_name: "mid",
                crate_type: "lib",
                target_kind: "lib",
                emit: "link",
                extra_args: &[],
                src_path: &mid_src,
                dep_extern_path: &dep_rlib_v1,
                out_dir: &mid_out,
                output_filename: "libmid.rlib",
                executable: false,
            });
            let resp_v1 = handle_request(&harness.context, &req_v1).unwrap();
            assert_eq!(resp_v1.disposition, WrapperDisposition::Compiled);
            assert_eq!(harness.rustc_invocation_count(), 1);

            let abi_ctx = abi_cutoff_context_for_request(&harness.context, &req_v1, &m1);
            let secondary_digest = early_cutoff::compute_eligible_abi_cutoff_action_digest(&abi_ctx)
                .unwrap()
                .expect("eligible secondary digest");
            let index_path =
                early_cutoff::abi_cutoff_index_path(&harness.options.state_dir, &secondary_digest).unwrap();
            assert!(index_path.is_file());
            let valid_entry = early_cutoff::read_abi_cutoff_index_entry_bounded(&index_path).unwrap();

            tamper(&index_path, &valid_entry);

            fs::remove_file(mid_out.join("libmid.rlib")).unwrap();
            let (m2, req_v2) = harness.build_request_and_manifest(&DownstreamBuildSpec {
                crate_name: "mid",
                crate_type: "lib",
                target_kind: "lib",
                emit: "link",
                extra_args: &[],
                src_path: &mid_src,
                dep_extern_path: &dep_rlib_v2,
                out_dir: &mid_out,
                output_filename: "libmid.rlib",
                executable: false,
            });
            assert_ne!(m1.input.action.action_ref, m2.input.action.action_ref);
            let resp_v2 = handle_request(&harness.context, &req_v2).unwrap();
            assert_eq!(
                resp_v2.disposition,
                WrapperDisposition::Compiled,
                "case={case_name} MUST fail closed to normal rustc compile"
            );
            assert_eq!(resp_v2.compiler_status, 0);
            assert_eq!(harness.rustc_invocation_count(), 2, "case={case_name} MUST invoke rustc");

            // After falling through cleanly and compiling, the secondary index sidecar
            // is atomically healed with the freshly published action.
            let healed = early_cutoff::read_abi_cutoff_index_entry_bounded(&index_path).unwrap();
            assert_eq!(healed.published_action_ref, m2.input.action.action_ref);
        };

        verify_case("tampered-json", &|path, _entry| {
            fs::write(path, b"{\"schema\":\"corrupted\"}").unwrap();
        });
        verify_case("mismatched-frontier", &|path, entry| {
            let mut mutated = entry.clone();
            mutated.frontier_digest_hex = blake3::hash(b"wrong-frontier").to_hex().to_string();
            fs::write(path, serde_json::to_vec(&mutated).unwrap()).unwrap();
        });
        verify_case("mismatched-output-contracts", &|path, entry| {
            let mut mutated = entry.clone();
            mutated.output_contracts_digest_hex = blake3::hash(b"wrong-contracts").to_hex().to_string();
            fs::write(path, serde_json::to_vec(&mutated).unwrap()).unwrap();
        });
        verify_case("oversize-sidecar", &|path, _entry| {
            let oversize = vec![b' '; usize::try_from(early_cutoff::MAX_ABI_CUTOFF_INDEX_BYTES).unwrap() + 16];
            fs::write(path, &oversize).unwrap();
        });
    }

    fn run_test_daemon_request_observed(
        options: DaemonOptions,
        policy: WrapperDaemonPolicy,
        request: WrapperRequest,
    ) -> WrapperResponse {
        let started = Arc::new(AtomicBool::new(false));
        let flushed = Arc::new(AtomicBool::new(false));
        let started_observer = Arc::clone(&started);
        let flushed_observer = Arc::clone(&flushed);
        let daemon = thread::spawn(move || {
            run_daemon_with_response_observer(
                options,
                Arc::new(move || started_observer.store(true, Ordering::SeqCst)),
                Arc::new(move || flushed_observer.store(true, Ordering::SeqCst)),
            )
        });
        wait_for_test_socket(&policy.socket_path, &daemon);
        for _ in 0..100 {
            if started.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(started.load(Ordering::SeqCst), "socket listener must actually start");
        assert!(!flushed.load(Ordering::SeqCst), "socket startup is not a valid request/response");
        let response = request_daemon(&policy, &request).unwrap();
        daemon.join().unwrap().unwrap();
        assert!(flushed.load(Ordering::SeqCst), "only a successful Rust response flush acknowledges readiness");
        assert_eq!(response.request_ref, request.request_ref);
        response
    }

    fn run_test_daemon_request(
        options: DaemonOptions,
        policy: WrapperDaemonPolicy,
        request: WrapperRequest,
    ) -> WrapperResponse {
        run_test_daemon_request_timed(options, policy, request).0
    }

    /// Returns the response and the elapsed time of the request round trip, measured only
    /// after the daemon has bound its socket.
    fn run_test_daemon_request_timed(
        options: DaemonOptions,
        policy: WrapperDaemonPolicy,
        request: WrapperRequest,
    ) -> (WrapperResponse, Duration) {
        let daemon = thread::spawn(move || run_daemon(options));
        wait_for_test_socket(&policy.socket_path, &daemon);
        let request_started = std::time::Instant::now();
        let response = request_daemon(&policy, &request).unwrap();
        let request_elapsed = request_started.elapsed();
        daemon.join().unwrap().unwrap();
        assert_eq!(response.request_ref, request.request_ref);
        (response, request_elapsed)
    }

    fn run_test_daemon_shutdown(mut options: DaemonOptions, policy: &WrapperDaemonPolicy) {
        options.run_once = false;
        let daemon = thread::spawn(move || run_daemon(options));
        wait_for_test_socket(&policy.socket_path, &daemon);
        SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
        daemon.join().unwrap().unwrap();
        assert!(!path_entry_exists(Path::new(&policy.socket_path)));
    }

    fn run_test_daemon_rejected_connection(options: DaemonOptions, policy: &WrapperDaemonPolicy, payload: &[u8]) {
        let flushed = Arc::new(AtomicBool::new(false));
        let flushed_observer = Arc::clone(&flushed);
        let daemon = thread::spawn(move || {
            run_daemon_with_response_observer(
                options,
                Arc::new(|| {}),
                Arc::new(move || flushed_observer.store(true, Ordering::SeqCst)),
            )
        });
        wait_for_test_socket(&policy.socket_path, &daemon);
        let mut stream = UnixStream::connect(&policy.socket_path).unwrap();
        stream.write_all(payload).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        daemon.join().unwrap().unwrap();
        assert!(!flushed.load(Ordering::SeqCst), "incomplete or invalid frames cannot acknowledge readiness");
        assert!(!path_entry_exists(Path::new(&policy.socket_path)));
    }

    /// Waits until the daemon has bound its socket. Daemon startup opens the store and the
    /// Rust cache, which takes well under a second on an idle host but several seconds on a
    /// saturated shared builder, so the bound is generous; a daemon that exits before binding
    /// fails immediately with its own error instead of a timeout.
    fn wait_for_test_socket(socket_path: &str, daemon: &thread::JoinHandle<Result<(), Error>>) {
        const SOCKET_READY_DEADLINE: Duration = Duration::from_secs(60);
        const SOCKET_POLL_INTERVAL: Duration = Duration::from_millis(5);
        let started = std::time::Instant::now();
        loop {
            if path_entry_exists(Path::new(socket_path)) {
                return;
            }
            assert!(!daemon.is_finished(), "daemon exited before binding {socket_path}");
            let waited = started.elapsed();
            assert!(
                waited < SOCKET_READY_DEADLINE,
                "daemon socket {socket_path} did not become ready within {} ms",
                waited.as_millis()
            );
            thread::sleep(SOCKET_POLL_INTERVAL);
        }
    }

    fn find_test_executable(name: &str) -> PathBuf {
        let path = std::env::var_os("PATH").unwrap();
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join(name);
            if candidate.is_file() {
                assert!(!candidate.as_os_str().is_empty());
                return candidate;
            }
        }
        panic!("test executable is absent: {name}");
    }

    fn write_policy_fixture(root: &Path, policy: &WrapperDaemonPolicy) -> PathBuf {
        let path = root.join("policy.json");
        fs::write(&path, serde_json::to_vec(policy).unwrap()).unwrap();
        assert!(path.is_file());
        path
    }

    #[test]
    fn real_rustc_canonical_bwrap_remap_produces_bit_identical_rlib_and_rmeta_across_host_paths() {
        const ARTIFACT_LIMIT_BYTES: u64 = 64 * 1024 * 1024;
        const EXECUTABLE_LIMIT_BYTES: u64 = crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES;
        const ELAPSED_LIMIT_MILLIS: u64 = 30_000;
        const STREAM_LIMIT_BYTES: u64 = 65_536;
        const SAMPLE_CRATE_SRC: &str = concat!(
            "pub fn source_file_path() -> &'static str { file!() }\n",
            "pub fn module_and_line() -> (&'static str, u32) { (file!(), line!()) }\n",
            "pub fn deterministic_sum(a: u64, b: u64) -> u64 { a.wrapping_add(b).wrapping_mul(31) }\n",
        );

        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_str().unwrap().to_string();
        let bwrap_path = find_test_executable(BWRAP_BASENAME);
        let bwrap_text = bwrap_path.to_str().unwrap().to_string();
        let bwrap_digest = hash_file_bounded(&bwrap_path, ARTIFACT_LIMIT_BYTES).unwrap();
        let rustc_path = fs::canonicalize(find_test_executable("rustc")).unwrap();
        let rustc_text = rustc_path.to_str().unwrap().to_string();
        let rustc_digest = hash_file_bounded(&rustc_path, EXECUTABLE_LIMIT_BYTES).unwrap();

        let mut readable_roots = vec!["/nix/store".to_string(), root_text.clone()];
        readable_roots.sort();
        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "bwrap-cross-path-remap-repro-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::Off,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots,
            writable_roots: vec![root_text.clone()],
            allowed_environment: Vec::new(),
            effects: crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            },
            limits: crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: ELAPSED_LIMIT_MILLIS,
                stdout_bytes: STREAM_LIMIT_BYTES,
                stderr_bytes: STREAM_LIMIT_BYTES,
                artifact_bytes: ARTIFACT_LIMIT_BYTES,
            },
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: bwrap_text,
            sandbox_program_blake3: bwrap_digest.clone(),
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: false,
            local_writes_enabled: false,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: true,
            entropy_gate_policy: ArtifactEntropyGatePolicy::FailClosed,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: false,
            synthesize_cargo_contracts: false,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();

        let options = DaemonOptions {
            policy_path: write_policy_fixture(root.path(), &policy),
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };
        let context = open_daemon_context(&options).unwrap();

        let compile_in_tree = |tree_rel: &str,
                               enable_remap: bool|
         -> (PathBuf, PathBuf, String, String, Vec<u8>, Vec<u8>) {
            let tree_root = root.path().join(tree_rel);
            let work_dir = tree_root.join("work");
            let src_dir = work_dir.join("src");
            let stage_dir = tree_root.join("stage");
            fs::create_dir_all(&src_dir).unwrap();
            fs::create_dir_all(&stage_dir).unwrap();
            let src_path = src_dir.join("lib.rs");
            fs::write(&src_path, SAMPLE_CRATE_SRC).unwrap();
            let src_digest = hash_file_bounded(&src_path, ARTIFACT_LIMIT_BYTES).unwrap();

            let work_text = work_dir.to_str().unwrap().to_string();
            let stage_text = stage_dir.to_str().unwrap().to_string();
            let src_text = src_path.to_str().unwrap().to_string();
            let base_args = vec![
                "--crate-name".to_string(),
                "repro_demo".to_string(),
                "--crate-type".to_string(),
                "rlib".to_string(),
                "--emit=link,metadata".to_string(),
                "-C".to_string(),
                "debuginfo=2".to_string(),
                "--out-dir".to_string(),
                stage_text.clone(),
                src_text.clone(),
            ];
            let declared_inputs = vec![
                DeclaredInput {
                    role: "compiler".to_string(),
                    path: rustc_text.clone(),
                    kind: DeclaredInputKind::File,
                    digest_blake3: rustc_digest.clone(),
                },
                DeclaredInput {
                    role: "source".to_string(),
                    path: src_text,
                    kind: DeclaredInputKind::File,
                    digest_blake3: src_digest,
                },
                DeclaredInput {
                    role: "sysroot".to_string(),
                    path: "/nix/store".to_string(),
                    kind: DeclaredInputKind::Directory,
                    digest_blake3: bwrap_digest.clone(),
                },
            ];
            let final_args = if enable_remap {
                apply_canonical_remap_args(&rustc_text, &work_text, &stage_dir, &declared_inputs, &base_args).unwrap()
            } else {
                base_args
            };

            let rlib_path = stage_dir.join("librepro_demo.rlib");
            let rmeta_path = stage_dir.join("librepro_demo.rmeta");
            let request = seal_wrapper_request(WrapperRequestInput {
                manifest_path: None,
                expected_manifest_ref: None,
                real_compiler_path: rustc_text.clone(),
                arguments: final_args.clone(),
                admitted_environment: BTreeMap::new(),
                working_directory: work_text.clone(),
                output_contracts: vec![WrapperOutputContract {
                    staged_relative_path: "librepro_demo.rlib".to_string(),
                    destination_path: rlib_path.display().to_string(),
                    kind: WrapperArtifactKind::File,
                    max_bytes: ARTIFACT_LIMIT_BYTES,
                    executable: false,
                }],
            })
            .unwrap();

            let output = execute_compiler(&context, &request, &declared_inputs, &stage_dir, &final_args).unwrap();
            assert_eq!(output.status, 0, "rustc in bwrap failed: {}", String::from_utf8_lossy(&output.stderr));
            let rlib_bytes = fs::read(&rlib_path).unwrap();
            let rmeta_bytes = fs::read(&rmeta_path).unwrap();
            assert!(!rlib_bytes.is_empty());
            assert!(!rmeta_bytes.is_empty());
            (work_dir, stage_dir, work_text, stage_text, rlib_bytes, rmeta_bytes)
        };

        // Build identical crate in TWO completely different host directory trees with canonical remap +
        // bwrap.
        let (_work_a, _stage_a, work_a_text, stage_a_text, rlib_a, rmeta_a) = compile_in_tree("tree-alpha-short", true);
        let (_work_b, _stage_b, work_b_text, stage_b_text, rlib_b, rmeta_b) =
            compile_in_tree("tree-beta-much-longer-path/nested/deep", true);

        let rlib_a_digest = blake3::hash(&rlib_a).to_hex().to_string();
        let rlib_b_digest = blake3::hash(&rlib_b).to_hex().to_string();
        let rmeta_a_digest = blake3::hash(&rmeta_a).to_hex().to_string();
        let rmeta_b_digest = blake3::hash(&rmeta_b).to_hex().to_string();

        assert_eq!(rlib_a_digest, rlib_b_digest, "remapped .rlib BLAKE3 MUST be 100% bit-for-bit identical");
        assert_eq!(rlib_a, rlib_b, "remapped .rlib bytes MUST be identical");
        assert_eq!(rmeta_a_digest, rmeta_b_digest, "remapped .rmeta BLAKE3 MUST be 100% bit-for-bit identical");
        assert_eq!(rmeta_a, rmeta_b, "remapped .rmeta bytes MUST be identical");

        // Both trees pass FailClosed entropy gate with ZERO leaks.
        for (label, work_text, stage_text, rlib, rmeta) in [
            ("tree-alpha-short", &work_a_text, &stage_a_text, &rlib_a, &rmeta_a),
            ("tree-beta-much-longer-path", &work_b_text, &stage_b_text, &rlib_b, &rmeta_b),
        ] {
            let candidates = [
                ArtifactEntropyCandidate {
                    relative_path: "librepro_demo.rlib",
                    bytes: rlib.as_slice(),
                },
                ArtifactEntropyCandidate {
                    relative_path: "librepro_demo.rmeta",
                    bytes: rmeta.as_slice(),
                },
            ];
            let forbidden = [root_text.as_str(), work_text.as_str(), stage_text.as_str()];
            let outcome =
                evaluate_artifact_entropy_gate(ArtifactEntropyGatePolicy::FailClosed, &candidates, &forbidden);
            assert!(
                outcome.allow_cache_publication && outcome.is_clean(),
                "{label} must pass FailClosed entropy gate with zero leaks: {outcome:?}"
            );
            assert_eq!(outcome.total_finding_count, 0);
            assert_eq!(outcome.reason_code, None);
            assert!(outcome.artifact_reports.is_empty());
        }

        // Compile WITHOUT --remap-path-prefix -> FailClosed entropy gate MUST catch host path leak and
        // reject.
        let (_work_u, _stage_u, work_u_text, stage_u_text, rlib_u, rmeta_u) =
            compile_in_tree("tree-unremapped-leak", false);
        let unremapped_candidates = [
            ArtifactEntropyCandidate {
                relative_path: "librepro_demo.rlib",
                bytes: rlib_u.as_slice(),
            },
            ArtifactEntropyCandidate {
                relative_path: "librepro_demo.rmeta",
                bytes: rmeta_u.as_slice(),
            },
        ];
        let unremapped_forbidden = [root_text.as_str(), work_u_text.as_str(), stage_u_text.as_str()];
        let leak_outcome = evaluate_artifact_entropy_gate(
            ArtifactEntropyGatePolicy::FailClosed,
            &unremapped_candidates,
            &unremapped_forbidden,
        );
        assert!(!leak_outcome.allow_cache_publication, "unremapped build MUST be blocked by FailClosed gate");
        assert!(leak_outcome.is_blocked());
        assert_eq!(leak_outcome.reason_code.as_deref(), Some(ARTIFACT_ENTROPY_LEAK_REASON_CODE));
        assert!(leak_outcome.total_finding_count > 0);
        assert!(!leak_outcome.artifact_reports.is_empty());
    }

    #[test]
    fn daemon_entropy_gate_rejects_unremapped_cache_admission_and_allows_canonical_remap() {
        const LEAKY_CRATE_SRC: &str = concat!(
            "pub fn embedded_host_path() -> &'static str { file!() }\n",
            "pub fn compute(x: i32) -> i32 { x.wrapping_mul(7) }\n",
        );

        let run_case = |case_id: &str,
                        canonical_remap_enabled: bool,
                        entropy_gate_policy: ArtifactEntropyGatePolicy|
         -> (
            EarlyCutoffDaemonHarness,
            WrapperInvocationManifest,
            WrapperRequest,
            WrapperResponse,
            PathBuf,
        ) {
            let mut harness = EarlyCutoffDaemonHarness::new(case_id);
            harness.policy.canonical_remap_enabled = canonical_remap_enabled;
            harness.policy.entropy_gate_policy = entropy_gate_policy;
            validate_wrapper_policy(&harness.policy).unwrap();
            harness.options.policy_path = write_policy_fixture(harness.root.path(), &harness.policy);
            harness.context.policy.canonical_remap_enabled = canonical_remap_enabled;
            harness.context.policy.entropy_gate_policy = entropy_gate_policy;

            let dep_src = harness.root.path().join("dep.rs");
            let app_src = harness.root.path().join("app.rs");
            let dep_out = harness.root.path().join("dep-out");
            let app_out = harness.root.path().join("app-out");
            fs::write(&dep_src, "pub fn dep_fn(x: i32) -> i32 { x + 1 }\n").unwrap();
            fs::write(&app_src, LEAKY_CRATE_SRC).unwrap();
            let (_dep_rmeta, dep_rlib) = harness.compile_upstream_dep(&dep_src, &dep_out, 1);

            let (manifest, request) = harness.build_request_and_manifest(&DownstreamBuildSpec {
                crate_name: "gate_demo",
                crate_type: "lib",
                target_kind: "lib",
                emit: "link",
                extra_args: &["-C", "debuginfo=2"],
                src_path: &app_src,
                dep_extern_path: &dep_rlib,
                out_dir: &app_out,
                output_filename: "libgate_demo.rlib",
                executable: false,
            });
            let response = handle_request(&harness.context, &request).unwrap();
            let artifact_path = app_out.join("libgate_demo.rlib");
            (harness, manifest, request, response, artifact_path)
        };

        // 1. FailClosed without canonical remap: rejects cache admission with explicit reason code.
        let (fail_harness, fail_manifest, _fail_req, fail_resp, fail_artifact) =
            run_case("entropy-gate-fail-closed-reject-v1", false, ArtifactEntropyGatePolicy::FailClosed);
        assert_eq!(fail_resp.disposition, WrapperDisposition::Rejected, "{fail_resp:?}");
        assert_eq!(fail_resp.bypass_class, Some(WrapperBypassClass::PolicyRejected));
        assert_eq!(fail_resp.reason_codes, vec![ARTIFACT_ENTROPY_LEAK_REASON_CODE.to_string()]);
        assert_eq!(fail_resp.compiler_status, EXIT_PROTOCOL_FAILURE);
        assert!(!fail_resp.artifact_commit_complete);
        assert!(!fail_artifact.exists(), "rejected leaky artifact MUST NOT be committed");

        let probe_stage = fail_harness.root.path().join("probe-miss");
        let cache_probe = fail_harness
            .context
            .cache
            .restore_blocking(&fail_manifest.input.action, &probe_stage, &fail_harness.context.local_policy)
            .unwrap();
        assert_ne!(
            cache_probe.disposition,
            crunch_rust_cache::CACHE_DISPOSITION_HIT,
            "rejected leaky artifact MUST NOT be admitted to local cache"
        );

        // 2. Advisory without canonical remap: allows legacy build and publishes normally.
        let (_adv_harness, _adv_manifest, _adv_req, adv_resp, adv_artifact) =
            run_case("entropy-gate-advisory-allow-v1", false, ArtifactEntropyGatePolicy::Advisory);
        assert_eq!(adv_resp.disposition, WrapperDisposition::Compiled, "{adv_resp:?}");
        assert_eq!(adv_resp.compiler_status, 0);
        assert!(adv_resp.artifact_commit_complete);
        assert!(adv_artifact.is_file());

        // 3. FailClosed WITH canonical remap enabled: passes entropy gate, publishes, and serves cache hit.
        let (pass_harness, _pass_manifest, pass_req, pass_resp, pass_artifact) =
            run_case("entropy-gate-fail-closed-remapped-v1", true, ArtifactEntropyGatePolicy::FailClosed);
        assert_eq!(pass_resp.disposition, WrapperDisposition::Compiled, "{pass_resp:?}");
        assert_eq!(pass_resp.compiler_status, 0, "stderr={}", String::from_utf8_lossy(&pass_resp.stderr));
        assert!(pass_resp.artifact_commit_complete);
        assert!(pass_artifact.is_file());
        assert_eq!(pass_harness.rustc_invocation_count(), 1);
        let compiled_bytes = fs::read(&pass_artifact).unwrap();

        fs::remove_file(&pass_artifact).unwrap();
        let hit_resp = handle_request(&pass_harness.context, &pass_req).unwrap();
        assert_eq!(hit_resp.disposition, WrapperDisposition::LocalHit, "{hit_resp:?}");
        assert_eq!(hit_resp.compiler_status, 0);
        assert!(hit_resp.artifact_commit_complete);
        assert_eq!(pass_harness.rustc_invocation_count(), 1, "LocalHit MUST NOT re-invoke rustc");
        assert_eq!(fs::read(&pass_artifact).unwrap(), compiled_bytes);

        // Non-rustc compiler / mock script is preserved untouched by apply_canonical_remap_args.
        let mock_args = vec!["input.txt".to_string(), "output.bin".to_string()];
        let preserved =
            apply_canonical_remap_args("/tmp/mock-compiler", "/tmp/work", Path::new("/tmp/stage"), &[], &mock_args)
                .unwrap();
        assert_eq!(preserved, mock_args);
    }

    #[test]
    fn daemon_opt_in_canonicalize_ar_outputs_normalizes_rlib_before_cache_admission_and_hit() {
        let mut harness = EarlyCutoffDaemonHarness::new("canonicalize-ar-outputs-v1");
        harness.policy.canonical_remap_enabled = true;
        harness.policy.entropy_gate_policy = ArtifactEntropyGatePolicy::FailClosed;
        harness.policy.canonicalize_ar_outputs = true;
        validate_wrapper_policy(&harness.policy).unwrap();
        harness.options.policy_path = write_policy_fixture(harness.root.path(), &harness.policy);
        harness.context.policy.canonical_remap_enabled = true;
        harness.context.policy.entropy_gate_policy = ArtifactEntropyGatePolicy::FailClosed;
        harness.context.policy.canonicalize_ar_outputs = true;

        let dep_src = harness.root.path().join("dep.rs");
        let app_src = harness.root.path().join("app.rs");
        let dep_out = harness.root.path().join("dep-out");
        let app_out = harness.root.path().join("app-out");
        fs::write(&dep_src, "pub fn dep_add(x: i32) -> i32 { x + 3 }\n").unwrap();
        fs::write(&app_src, "pub fn app_calc(x: i32) -> i32 { dep::dep_add(x) * 2 }\n").unwrap();
        let (_dep_rmeta, dep_rlib) = harness.compile_upstream_dep(&dep_src, &dep_out, 1);

        let (_manifest, request) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "canon_ar_demo",
            crate_type: "lib",
            target_kind: "lib",
            emit: "link",
            extra_args: &[],
            src_path: &app_src,
            dep_extern_path: &dep_rlib,
            out_dir: &app_out,
            output_filename: "libcanon_ar_demo.rlib",
            executable: false,
        });

        let compile_resp = handle_request(&harness.context, &request).unwrap();
        assert_eq!(compile_resp.disposition, WrapperDisposition::Compiled, "{compile_resp:?}");
        assert_eq!(compile_resp.compiler_status, 0);
        assert!(compile_resp.artifact_commit_complete);

        let rlib_path = app_out.join("libcanon_ar_demo.rlib");
        let rlib_bytes = fs::read(&rlib_path).unwrap();
        assert!(crunch_rust_cache_core::has_gnu_ar_magic(&rlib_bytes));

        // Committed .rlib MUST already be canonical (second canonicalize pass is a no-op).
        let (recheck_bytes, recheck_report) =
            crunch_rust_cache_core::canonicalize_ar_archive(&rlib_bytes, ArCanonicalizeOptions {
                sort_regular_members: true,
            })
            .expect("canonicalized rlib must parse cleanly");
        assert!(!recheck_report.changed, "committed rlib must already be canonical: {recheck_report:?}");
        assert_eq!(recheck_report.headers_normalized, 0);
        assert!(recheck_report.has_symbol_table);
        assert_eq!(recheck_bytes, rlib_bytes);

        // Local cache hit serves the exact same canonicalized bytes without re-invoking rustc.
        fs::remove_file(&rlib_path).unwrap();
        let hit_resp = handle_request(&harness.context, &request).unwrap();
        assert_eq!(hit_resp.disposition, WrapperDisposition::LocalHit, "{hit_resp:?}");
        assert_eq!(harness.rustc_invocation_count(), 1);
        assert_eq!(fs::read(&rlib_path).unwrap(), rlib_bytes);
    }

    #[test]
    fn canonicalize_staged_archive_outputs_normalizes_all_four_formats_passes_non_archives_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path();

        // 1. Non-canonical GNU ar (.a)
        let mut ar_bytes = Vec::new();
        ar_bytes.extend_from_slice(crunch_rust_cache_core::canonical_ar::AR_MAGIC);
        let ar_hdr = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8o}{:<10}`\n",
            "b.o/", 1_700_000_001u64, 1000u32, 1000u32, 0o100644u32, 4usize
        );
        ar_bytes.extend_from_slice(ar_hdr.as_bytes());
        ar_bytes.extend_from_slice(b"bbbb");
        let ar_hdr2 = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8o}{:<10}`\n",
            "a.o/", 1_700_000_002u64, 1000u32, 1000u32, 0o100644u32, 4usize
        );
        ar_bytes.extend_from_slice(ar_hdr2.as_bytes());
        ar_bytes.extend_from_slice(b"aaaa");

        // 2. Non-canonical USTAR tar (.tar)
        let mut tar_hdr = [0u8; 512];
        tar_hdr[..7].copy_from_slice(b"foo.txt");
        tar_hdr[100..108].copy_from_slice(b"0000600\0");
        tar_hdr[108..116].copy_from_slice(b"0001750\0");
        tar_hdr[116..124].copy_from_slice(b"0001750\0");
        tar_hdr[124..136].copy_from_slice(b"00000000004\0");
        tar_hdr[136..148].copy_from_slice(b"14524705201\0");
        tar_hdr[148..156].copy_from_slice(b"        ");
        tar_hdr[156] = b'0';
        tar_hdr[257..263].copy_from_slice(b"ustar\0");
        tar_hdr[263..265].copy_from_slice(b"00");
        let tar_cksum: u32 = tar_hdr.iter().map(|&b| u32::from(b)).sum();
        tar_hdr[148..156].copy_from_slice(format!("{tar_cksum:06o}\0 ").as_bytes());
        let mut tar_bytes = Vec::new();
        tar_bytes.extend_from_slice(&tar_hdr);
        tar_bytes.extend_from_slice(b"data");
        tar_bytes.resize(512 + 512 + 1024, 0);

        // 3. Non-canonical ZIP (.zip)
        let zip_canon =
            crunch_rust_cache_core::build_canonical_zip_archive(&[crunch_rust_cache_core::CanonicalZipEntry::file(
                "hello.txt",
                b"zip-body",
                false,
            )])
            .unwrap();
        // Flip DOS time field in local header (offset 10..12) and central dir (find PK\x01\x02) so it is
        // non-canonical.
        let mut zip_bytes = zip_canon.clone();
        zip_bytes[10] = 0x34;
        zip_bytes[11] = 0x12;
        let cd_pos = zip_bytes.windows(4).position(|w| w == [0x50, 0x4b, 0x01, 0x02]).unwrap();
        zip_bytes[cd_pos + 12] = 0x34;
        zip_bytes[cd_pos + 13] = 0x12;

        // 4. Non-canonical Gzip (.gz)
        let plain = b"hello world\n";
        let deflate_body: &[u8] = &[
            0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0xe1, 0x02, 0x00,
        ];
        let mut crc = 0xFFFF_FFFF_u32;
        for &byte in plain {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if (crc & 1) != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        let crc = !crc;
        let mut gz_bytes = vec![0x1f, 0x8b, 0x08, 0x08, 0x78, 0x56, 0x34, 0x12, 0x02, 0x00];
        gz_bytes.extend_from_slice(b"orig.txt\0");
        gz_bytes.extend_from_slice(deflate_body);
        gz_bytes.extend_from_slice(&crc.to_le_bytes());
        gz_bytes.extend_from_slice(&(plain.len() as u32).to_le_bytes());

        // 5. Non-archive ELF/text
        let elf_bytes = b"\x7fELF\x02\x01\x01\x00not-an-archive-payload";

        fs::write(stage.join("libdemo.a"), &ar_bytes).unwrap();
        fs::write(stage.join("bundle.tar"), &tar_bytes).unwrap();
        fs::write(stage.join("wheel.zip"), &zip_bytes).unwrap();
        fs::write(stage.join("artifact.gz"), &gz_bytes).unwrap();
        fs::write(stage.join("unit.o"), elf_bytes).unwrap();

        let make_contract = |name: &str| WrapperOutputContract {
            staged_relative_path: name.to_string(),
            destination_path: format!("/out/{name}"),
            kind: WrapperArtifactKind::File,
            executable: false,
            max_bytes: 1_048_576,
        };
        let contracts = vec![
            make_contract("libdemo.a"),
            make_contract("bundle.tar"),
            make_contract("wheel.zip"),
            make_contract("artifact.gz"),
            make_contract("unit.o"),
        ];

        assert!(canonicalize_staged_archive_outputs(stage, &contracts).unwrap());
        // Second pass MUST be strictly idempotent (any_changed == false).
        assert!(!canonicalize_staged_archive_outputs(stage, &contracts).unwrap());
        // Non-archive bytes untouched.
        assert_eq!(fs::read(stage.join("unit.o")).unwrap().as_slice(), elf_bytes);
        // ZIP normalized back to canonical bytes.
        assert_eq!(fs::read(stage.join("wheel.zip")).unwrap(), zip_canon);

        // Corrupt archive MUST fail closed.
        fs::write(stage.join("corrupt.zip"), b"PK\x03\x04truncated").unwrap();
        let corrupt_contracts = vec![make_contract("corrupt.zip")];
        assert!(canonicalize_staged_archive_outputs(stage, &corrupt_contracts).is_err());
    }

    #[test]
    fn daemon_opt_in_canonicalize_archive_outputs_normalizes_rlib_and_serves_local_hit() {
        let mut harness = EarlyCutoffDaemonHarness::new("canonicalize-archive-outputs-v1");
        harness.policy.canonical_remap_enabled = true;
        harness.policy.entropy_gate_policy = ArtifactEntropyGatePolicy::FailClosed;
        harness.policy.canonicalize_archive_outputs = true;
        validate_wrapper_policy(&harness.policy).unwrap();
        harness.options.policy_path = write_policy_fixture(harness.root.path(), &harness.policy);
        harness.context.policy.canonical_remap_enabled = true;
        harness.context.policy.entropy_gate_policy = ArtifactEntropyGatePolicy::FailClosed;
        harness.context.policy.canonicalize_archive_outputs = true;

        let dep_src = harness.root.path().join("dep.rs");
        let app_src = harness.root.path().join("app.rs");
        let dep_out = harness.root.path().join("dep-out");
        let app_out = harness.root.path().join("app-out");
        fs::write(&dep_src, "pub fn dep_mul(x: i32) -> i32 { x * 5 }\n").unwrap();
        fs::write(&app_src, "pub fn app_run(x: i32) -> i32 { dep::dep_mul(x) + 1 }\n").unwrap();
        let (_dep_rmeta, dep_rlib) = harness.compile_upstream_dep(&dep_src, &dep_out, 1);

        let (_manifest, request) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "canon_archive_demo",
            crate_type: "lib",
            target_kind: "lib",
            emit: "link",
            extra_args: &[],
            src_path: &app_src,
            dep_extern_path: &dep_rlib,
            out_dir: &app_out,
            output_filename: "libcanon_archive_demo.rlib",
            executable: false,
        });

        let compile_resp = handle_request(&harness.context, &request).unwrap();
        assert_eq!(compile_resp.disposition, WrapperDisposition::Compiled, "{compile_resp:?}");
        assert!(compile_resp.artifact_commit_complete);

        let rlib_path = app_out.join("libcanon_archive_demo.rlib");
        let rlib_bytes = fs::read(&rlib_path).unwrap();
        let (_, report) = crunch_rust_cache_core::canonicalize_known_archive(&rlib_bytes, ArCanonicalizeOptions {
            sort_regular_members: true,
        })
        .expect("committed rlib must parse via unified canonicalizer");
        assert!(!report.changed, "committed rlib must already be canonical: {report:?}");
        assert_eq!(report.format, ArchiveFormat::Ar);

        fs::remove_file(&rlib_path).unwrap();
        let hit_resp = handle_request(&harness.context, &request).unwrap();
        assert_eq!(hit_resp.disposition, WrapperDisposition::LocalHit, "{hit_resp:?}");
        assert_eq!(harness.rustc_invocation_count(), 1);
        assert_eq!(fs::read(&rlib_path).unwrap(), rlib_bytes);
    }

    #[test]
    fn canonicalize_staged_elf_outputs_normalizes_build_id_preserves_exec_mode_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path();

        let make_elf = |build_id: &[u8]| -> Vec<u8> {
            let mut note = Vec::new();
            note.extend_from_slice(&4u32.to_le_bytes());
            note.extend_from_slice(&u32::try_from(build_id.len()).unwrap().to_le_bytes());
            note.extend_from_slice(&3u32.to_le_bytes());
            note.extend_from_slice(b"GNU\0");
            note.extend_from_slice(build_id);
            while !note.len().is_multiple_of(4) {
                note.push(0);
            }
            let shstrtab = b"\0.note.gnu.build-id\0.shstrtab\0";
            let mut img = vec![0u8; 64];
            img[0..4].copy_from_slice(b"\x7fELF");
            img[4] = 2;
            img[5] = 1;
            img[6] = 1;
            let note_off = u64::try_from(img.len()).unwrap();
            img.extend_from_slice(&note);
            let str_off = u64::try_from(img.len()).unwrap();
            img.extend_from_slice(shstrtab);
            while !img.len().is_multiple_of(8) {
                img.push(0);
            }
            let shoff = u64::try_from(img.len()).unwrap();
            img[40..48].copy_from_slice(&shoff.to_le_bytes());
            img[52..54].copy_from_slice(&64u16.to_le_bytes());
            img[58..60].copy_from_slice(&64u16.to_le_bytes());
            img[60..62].copy_from_slice(&3u16.to_le_bytes());
            img[62..64].copy_from_slice(&2u16.to_le_bytes());
            img.extend_from_slice(&[0u8; 64]);
            let mut nhdr = [0u8; 64];
            nhdr[0..4].copy_from_slice(&1u32.to_le_bytes());
            nhdr[4..8].copy_from_slice(&7u32.to_le_bytes());
            nhdr[24..32].copy_from_slice(&note_off.to_le_bytes());
            nhdr[32..40].copy_from_slice(&u64::try_from(note.len()).unwrap().to_le_bytes());
            nhdr[48..56].copy_from_slice(&4u64.to_le_bytes());
            img.extend_from_slice(&nhdr);
            let mut shdr = [0u8; 64];
            shdr[0..4].copy_from_slice(&20u32.to_le_bytes());
            shdr[4..8].copy_from_slice(&3u32.to_le_bytes());
            shdr[24..32].copy_from_slice(&str_off.to_le_bytes());
            shdr[32..40].copy_from_slice(&u64::try_from(shstrtab.len()).unwrap().to_le_bytes());
            shdr[48..56].copy_from_slice(&1u64.to_le_bytes());
            img.extend_from_slice(&shdr);
            img
        };

        let bin_a = stage.join("app_a");
        let bin_b = stage.join("app_b");
        let plain = stage.join("dep.d");
        fs::write(&bin_a, make_elf(&[0x11; 20])).unwrap();
        fs::write(&bin_b, make_elf(&[0x22; 20])).unwrap();
        fs::write(&plain, b"dep: src/main.rs\n").unwrap();
        fs::set_permissions(&bin_a, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&bin_b, fs::Permissions::from_mode(0o755)).unwrap();

        let contracts = vec![
            WrapperOutputContract {
                staged_relative_path: "app_a".to_string(),
                destination_path: "/out/app_a".to_string(),
                kind: WrapperArtifactKind::File,
                executable: true,
                max_bytes: 1_048_576,
            },
            WrapperOutputContract {
                staged_relative_path: "app_b".to_string(),
                destination_path: "/out/app_b".to_string(),
                kind: WrapperArtifactKind::File,
                executable: true,
                max_bytes: 1_048_576,
            },
            WrapperOutputContract {
                staged_relative_path: "dep.d".to_string(),
                destination_path: "/out/dep.d".to_string(),
                kind: WrapperArtifactKind::File,
                executable: false,
                max_bytes: 1_048_576,
            },
        ];

        assert!(canonicalize_staged_elf_outputs(stage, &contracts).unwrap());
        // Pass 2 must be strictly idempotent.
        assert!(!canonicalize_staged_elf_outputs(stage, &contracts).unwrap());
        // Different build-IDs normalized to byte-identical outputs while preserving 0o755 mode.
        assert_eq!(fs::read(&bin_a).unwrap(), fs::read(&bin_b).unwrap());
        assert_eq!(fs::metadata(&bin_a).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read(&plain).unwrap().as_slice(), b"dep: src/main.rs\n");

        // Corrupt ELF64 LE must fail closed.
        let mut corrupt_elf = vec![0u8; 64];
        corrupt_elf[0..4].copy_from_slice(b"\x7fELF");
        corrupt_elf[4] = 2;
        corrupt_elf[5] = 1;
        corrupt_elf[6] = 1;
        fs::write(stage.join("corrupt.elf"), &corrupt_elf).unwrap();
        let corrupt_contracts = vec![WrapperOutputContract {
            staged_relative_path: "corrupt.elf".to_string(),
            destination_path: "/out/corrupt.elf".to_string(),
            kind: WrapperArtifactKind::File,
            executable: true,
            max_bytes: 1_048_576,
        }];
        assert!(canonicalize_staged_elf_outputs(stage, &corrupt_contracts).is_err());
    }

    #[test]
    fn canonicalize_staged_outputs_archive_plus_elf_mode_leaves_unsigned_and_signed_macho_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path();

        // Unsigned Mach-O 64-bit LE with LC_UUID (plus "ustar\0" at offset 257 to prove
        // Mach-O is neither mutated nor misclassified as USTAR).
        let mut unsigned_macho = Vec::new();
        unsigned_macho.extend_from_slice(&[0xCF, 0xFA, 0xED, 0xFE]); // MH_MAGIC_64 LE
        unsigned_macho.extend_from_slice(&0x0100_000Cu32.to_le_bytes()); // CPU_TYPE_ARM64
        unsigned_macho.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
        unsigned_macho.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        unsigned_macho.extend_from_slice(&1u32.to_le_bytes()); // ncmds
        unsigned_macho.extend_from_slice(&24u32.to_le_bytes()); // sizeofcmds
        unsigned_macho.extend_from_slice(&0u32.to_le_bytes()); // flags
        unsigned_macho.extend_from_slice(&0u32.to_le_bytes()); // reserved
        unsigned_macho.extend_from_slice(&0x1Bu32.to_le_bytes()); // LC_UUID
        unsigned_macho.extend_from_slice(&24u32.to_le_bytes()); // cmdsize
        unsigned_macho.extend_from_slice(&[0x11; 16]);
        unsigned_macho.resize(512, 0);
        unsigned_macho[257..263].copy_from_slice(b"ustar\0");

        // Code-signed Mach-O 64-bit LE containing LC_UUID + LC_CODE_SIGNATURE (0x1D).
        let mut signed_macho = Vec::new();
        signed_macho.extend_from_slice(&[0xCF, 0xFA, 0xED, 0xFE]);
        signed_macho.extend_from_slice(&0x0100_000Cu32.to_le_bytes());
        signed_macho.extend_from_slice(&0u32.to_le_bytes());
        signed_macho.extend_from_slice(&2u32.to_le_bytes());
        signed_macho.extend_from_slice(&2u32.to_le_bytes()); // ncmds = 2
        signed_macho.extend_from_slice(&40u32.to_le_bytes()); // sizeofcmds = 24 + 16
        signed_macho.extend_from_slice(&0u32.to_le_bytes());
        signed_macho.extend_from_slice(&0u32.to_le_bytes());
        signed_macho.extend_from_slice(&0x1Bu32.to_le_bytes()); // LC_UUID
        signed_macho.extend_from_slice(&24u32.to_le_bytes());
        signed_macho.extend_from_slice(&[0x22; 16]);
        signed_macho.extend_from_slice(&0x1Du32.to_le_bytes()); // LC_CODE_SIGNATURE
        signed_macho.extend_from_slice(&16u32.to_le_bytes());
        signed_macho.extend_from_slice(&72u32.to_le_bytes());
        signed_macho.extend_from_slice(&32u32.to_le_bytes());
        signed_macho.extend_from_slice(&[0xAA; 32]);

        let unsigned_path = stage.join("unsigned_darwin_app");
        let signed_path = stage.join("signed_darwin_app");
        fs::write(&unsigned_path, &unsigned_macho).unwrap();
        fs::write(&signed_path, &signed_macho).unwrap();

        let contracts = vec![
            WrapperOutputContract {
                staged_relative_path: "unsigned_darwin_app".to_string(),
                destination_path: "/out/unsigned_darwin_app".to_string(),
                kind: WrapperArtifactKind::File,
                executable: true,
                max_bytes: 1_048_576,
            },
            WrapperOutputContract {
                staged_relative_path: "signed_darwin_app".to_string(),
                destination_path: "/out/signed_darwin_app".to_string(),
                kind: WrapperArtifactKind::File,
                executable: true,
                max_bytes: 1_048_576,
            },
        ];

        // Under (archives_enabled = true, elf_enabled = true), BOTH unsigned and code-signed
        // Mach-O 64-bit LE binaries MUST pass through untouched (Ok(false), zero mutation, zero error).
        let changed = canonicalize_staged_outputs(stage, &contracts, true, true)
            .expect("archives+elf mode must not reject Mach-O binaries");
        assert!(!changed, "archives+elf mode must not mutate Mach-O binaries");
        assert_eq!(fs::read(&unsigned_path).unwrap(), unsigned_macho);
        assert_eq!(fs::read(&signed_path).unwrap(), signed_macho);
    }

    #[test]
    fn daemon_opt_in_canonicalize_elf_outputs_normalizes_binary_executes_and_serves_local_hit() {
        let mut harness = EarlyCutoffDaemonHarness::new("canonicalize-elf-outputs-v1");
        harness.policy.canonical_remap_enabled = true;
        harness.policy.entropy_gate_policy = ArtifactEntropyGatePolicy::FailClosed;
        harness.policy.canonicalize_elf_outputs = true;
        validate_wrapper_policy(&harness.policy).unwrap();
        harness.options.policy_path = write_policy_fixture(harness.root.path(), &harness.policy);
        harness.context.policy.canonical_remap_enabled = true;
        harness.context.policy.entropy_gate_policy = ArtifactEntropyGatePolicy::FailClosed;
        harness.context.policy.canonicalize_elf_outputs = true;

        let dep_src = harness.root.path().join("dep.rs");
        let app_src = harness.root.path().join("main.rs");
        let dep_out = harness.root.path().join("dep-out");
        let app_out = harness.root.path().join("app-out");
        fs::write(&dep_src, "pub fn dep_val() -> i32 { 42 }\n").unwrap();
        fs::write(&app_src, "fn main() { println!(\"mantle-daemon-elf-ok:{}\", dep::dep_val()); }\n").unwrap();
        let (_dep_rmeta, dep_rlib) = harness.compile_upstream_dep(&dep_src, &dep_out, 1);

        let (_manifest, request) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "canon_elf_demo",
            crate_type: "bin",
            target_kind: "bin",
            emit: "link",
            extra_args: &[
                "-C",
                "link-arg=-Wl,--build-id=0x1111111111111111111111111111111111111111",
            ],
            src_path: &app_src,
            dep_extern_path: &dep_rlib,
            out_dir: &app_out,
            output_filename: "canon_elf_demo",
            executable: true,
        });

        let compile_resp = handle_request(&harness.context, &request).unwrap();
        assert_eq!(compile_resp.disposition, WrapperDisposition::Compiled, "{compile_resp:?}");
        assert!(compile_resp.artifact_commit_complete);

        let bin_path = app_out.join("canon_elf_demo");
        let bin_bytes = fs::read(&bin_path).unwrap();
        let (_, report) = canonicalize_elf64_le_build_id(&bin_bytes).expect("committed elf must parse");
        assert!(!report.changed, "committed elf must already be canonical: {report:?}");
        assert!(report.build_id_present);
        assert!(!report.build_id_normalized);
        assert_ne!(report.canonical_build_id_hex.as_deref(), Some("1111111111111111111111111111111111111111"));

        let run_out = Command::new(&bin_path).output().expect("execute canonicalized daemon binary");
        assert!(run_out.status.success(), "daemon binary failed: {}", String::from_utf8_lossy(&run_out.stderr));
        assert_eq!(String::from_utf8_lossy(&run_out.stdout).trim(), "mantle-daemon-elf-ok:42");

        fs::remove_file(&bin_path).unwrap();
        let hit_resp = handle_request(&harness.context, &request).unwrap();
        assert_eq!(hit_resp.disposition, WrapperDisposition::LocalHit, "{hit_resp:?}");
        assert_eq!(harness.rustc_invocation_count(), 1);
        assert_eq!(fs::read(&bin_path).unwrap(), bin_bytes);

        let hit_run = Command::new(&bin_path).output().expect("execute restored local-hit binary");
        assert!(hit_run.status.success());
        assert_eq!(String::from_utf8_lossy(&hit_run.stdout).trim(), "mantle-daemon-elf-ok:42");
    }

    #[test]
    fn daemon_dwarf_entropy_gate_blocks_unremapped_debuginfo_binary_and_allows_remapped_cache_hit() {
        // Pure binary with ZERO `file!()` usage: the host working directory and source file path
        // leak ONLY into ELF DWARF `.debug_str`/`.debug_line_str` under `-C debuginfo=2`.
        const DEBUGINFO_BIN_SRC: &str = concat!(
            "#[inline(never)]\n",
            "fn compute(x: i32) -> i32 { dep::dep_val().wrapping_add(x) }\n",
            "fn main() { println!(\"mantle-dwarf-gate-ok:{}\", compute(8)); }\n",
        );

        let run_case = |case_id: &str,
                        canonical_remap_enabled: bool,
                        entropy_gate_policy: ArtifactEntropyGatePolicy|
         -> (
            EarlyCutoffDaemonHarness,
            WrapperInvocationManifest,
            WrapperRequest,
            WrapperResponse,
            PathBuf,
        ) {
            let mut harness = EarlyCutoffDaemonHarness::new(case_id);
            harness.policy.canonical_remap_enabled = canonical_remap_enabled;
            harness.policy.entropy_gate_policy = entropy_gate_policy;
            validate_wrapper_policy(&harness.policy).unwrap();
            harness.options.policy_path = write_policy_fixture(harness.root.path(), &harness.policy);
            harness.context.policy.canonical_remap_enabled = canonical_remap_enabled;
            harness.context.policy.entropy_gate_policy = entropy_gate_policy;

            let dep_src = harness.root.path().join("dep.rs");
            let app_src = harness.root.path().join("main.rs");
            let dep_out = harness.root.path().join("dep-out");
            let app_out = harness.root.path().join("app-out");
            fs::write(&dep_src, "pub fn dep_val() -> i32 { 34 }\n").unwrap();
            fs::write(&app_src, DEBUGINFO_BIN_SRC).unwrap();
            let (_dep_rmeta, dep_rlib) = harness.compile_upstream_dep(&dep_src, &dep_out, 1);

            let (manifest, request) = harness.build_request_and_manifest(&DownstreamBuildSpec {
                crate_name: "dwarf_gate_bin",
                crate_type: "bin",
                target_kind: "bin",
                emit: "link",
                extra_args: &["-C", "debuginfo=2"],
                src_path: &app_src,
                dep_extern_path: &dep_rlib,
                out_dir: &app_out,
                output_filename: "dwarf_gate_bin",
                executable: true,
            });
            let response = handle_request(&harness.context, &request).unwrap();
            let artifact_path = app_out.join("dwarf_gate_bin");
            (harness, manifest, request, response, artifact_path)
        };

        // 1. FailClosed without canonical remap: DWARF `.debug_str`/`.debug_line_str` leak blocks cache
        //    admission and surfaces structured section-attributed telemetry in stderr.
        let (fail_harness, fail_manifest, _fail_req, fail_resp, fail_bin) =
            run_case("dwarf-gate-fail-closed-v1", false, ArtifactEntropyGatePolicy::FailClosed);
        assert_eq!(fail_resp.disposition, WrapperDisposition::Rejected, "{fail_resp:?}");
        assert_eq!(fail_resp.bypass_class, Some(WrapperBypassClass::PolicyRejected));
        assert_eq!(fail_resp.reason_codes, vec![ARTIFACT_ENTROPY_LEAK_REASON_CODE.to_string()]);
        assert_eq!(fail_resp.compiler_status, EXIT_PROTOCOL_FAILURE);
        assert!(!fail_resp.artifact_commit_complete);
        assert!(!fail_bin.exists(), "rejected leaky ELF binary MUST NOT be committed");

        let stderr_text = String::from_utf8_lossy(&fail_resp.stderr);
        assert!(
            stderr_text.contains("mantle-rustc-wrapper:rejected:artifact-entropy-leak-detected"),
            "missing rejection header in stderr: {stderr_text}"
        );
        assert!(
            stderr_text.contains("mantle-rustc-wrapper:dwarf-leak:artifact=dwarf_gate_bin:section=.debug_str:")
                || stderr_text
                    .contains("mantle-rustc-wrapper:dwarf-leak:artifact=dwarf_gate_bin:section=.debug_line_str:"),
            "missing structured DWARF section-attributed leak telemetry in stderr: {stderr_text}"
        );

        let probe_stage = fail_harness.root.path().join("probe-dwarf-miss");
        let cache_probe = fail_harness
            .context
            .cache
            .restore_blocking(&fail_manifest.input.action, &probe_stage, &fail_harness.context.local_policy)
            .unwrap();
        assert_ne!(
            cache_probe.disposition,
            crunch_rust_cache::CACHE_DISPOSITION_HIT,
            "rejected DWARF-leaky ELF binary MUST NOT be admitted to local cache"
        );

        // 2. Advisory without canonical remap: compiles & commits normally while direct gate evaluation
        //    surfaces structured DWARF section-attributed leaks even with empty custom prefixes.
        let (_adv_harness, _adv_manifest, _adv_req, adv_resp, adv_bin) =
            run_case("dwarf-gate-advisory-v1", false, ArtifactEntropyGatePolicy::Advisory);
        assert_eq!(adv_resp.disposition, WrapperDisposition::Compiled, "{adv_resp:?}");
        assert_eq!(adv_resp.compiler_status, 0);
        assert!(adv_resp.artifact_commit_complete);
        assert!(adv_bin.is_file());
        let adv_bytes = fs::read(&adv_bin).unwrap();
        let direct_outcome = evaluate_artifact_entropy_gate(
            ArtifactEntropyGatePolicy::FailClosed,
            &[ArtifactEntropyCandidate {
                relative_path: "dwarf_gate_bin",
                bytes: &adv_bytes,
            }],
            &[],
        );
        assert!(direct_outcome.is_blocked());
        assert!(direct_outcome.total_dwarf_leak_count > 0);
        assert!(direct_outcome.artifact_reports[0].dwarf_string_path_leaks.iter().any(|leak| {
            matches!(leak.section_name.as_str(), ".debug_str" | ".debug_line_str")
                && leak.leaked_path.contains("main.rs")
        }));

        // 3. FailClosed WITH canonical remap (`--remap-path-prefix=...=/build/work`): passes the DWARF
        //    entropy gate cleanly, populates the local cache, executes, and serves LocalHit.
        let (pass_harness, _pass_manifest, pass_req, pass_resp, pass_bin) =
            run_case("dwarf-gate-fail-closed-remapped-v1", true, ArtifactEntropyGatePolicy::FailClosed);
        assert_eq!(pass_resp.disposition, WrapperDisposition::Compiled, "{pass_resp:?}");
        assert_eq!(pass_resp.compiler_status, 0, "stderr={}", String::from_utf8_lossy(&pass_resp.stderr));
        assert!(pass_resp.artifact_commit_complete);
        assert!(pass_bin.is_file());
        assert_eq!(pass_harness.rustc_invocation_count(), 1);
        let compiled_bytes = fs::read(&pass_bin).unwrap();

        let clean_outcome = evaluate_artifact_entropy_gate(
            ArtifactEntropyGatePolicy::FailClosed,
            &[ArtifactEntropyCandidate {
                relative_path: "dwarf_gate_bin",
                bytes: &compiled_bytes,
            }],
            &[],
        );
        assert!(clean_outcome.allow_cache_publication && clean_outcome.is_clean(), "{clean_outcome:?}");
        assert_eq!(clean_outcome.total_dwarf_leak_count, 0);

        let exec_out = Command::new(&pass_bin).output().expect("execute remapped debuginfo binary");
        assert!(exec_out.status.success());
        assert_eq!(String::from_utf8_lossy(&exec_out.stdout).trim(), "mantle-dwarf-gate-ok:42");

        fs::remove_file(&pass_bin).unwrap();
        let hit_resp = handle_request(&pass_harness.context, &pass_req).unwrap();
        assert_eq!(hit_resp.disposition, WrapperDisposition::LocalHit, "{hit_resp:?}");
        assert_eq!(hit_resp.compiler_status, 0);
        assert!(hit_resp.artifact_commit_complete);
        assert_eq!(pass_harness.rustc_invocation_count(), 1, "LocalHit MUST NOT re-invoke rustc");
        assert_eq!(fs::read(&pass_bin).unwrap(), compiled_bytes);
    }

    #[test]
    fn daemon_dwarf_entropy_gate_respects_tight_max_response_bytes_without_fail_open_bypass() {
        let mut harness = EarlyCutoffDaemonHarness::new("dwarf-gate-tight-resp-v1");
        harness.policy.failure_mode = WrapperFailureMode::FailOpen;
        harness.policy.canonical_remap_enabled = false;
        harness.policy.entropy_gate_policy = ArtifactEntropyGatePolicy::FailClosed;
        harness.policy.max_response_bytes = 1_024;
        validate_wrapper_policy(&harness.policy).unwrap();
        harness.options.policy_path = write_policy_fixture(harness.root.path(), &harness.policy);
        harness.context.policy.failure_mode = WrapperFailureMode::FailOpen;
        harness.context.policy.canonical_remap_enabled = false;
        harness.context.policy.entropy_gate_policy = ArtifactEntropyGatePolicy::FailClosed;
        harness.context.policy.max_response_bytes = 1_024;

        let dep_src = harness.root.path().join("dep.rs");
        let app_src = harness.root.path().join("main.rs");
        let dep_out = harness.root.path().join("dep-out");
        let app_out = harness.root.path().join("app-out");
        fs::write(&dep_src, "pub fn dep_val() -> i32 { 11 }\n").unwrap();
        fs::write(&app_src, "fn main() { println!(\"{}\", dep::dep_val()); }\n").unwrap();
        let (_dep_rmeta, dep_rlib) = harness.compile_upstream_dep(&dep_src, &dep_out, 1);

        let (manifest, request) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "tight_resp_bin",
            crate_type: "bin",
            target_kind: "bin",
            emit: "link",
            extra_args: &["-C", "debuginfo=2"],
            src_path: &app_src,
            dep_extern_path: &dep_rlib,
            out_dir: &app_out,
            output_filename: "tight_resp_bin",
            executable: true,
        });

        // Under FailOpen + FailClosed entropy gate + tight max_response_bytes=1024, appending
        // optional DWARF diagnostic lines MUST NOT overflow max_response_bytes or fail the request
        // (which would trigger a FailOpen bypass).
        let response = handle_request(&harness.context, &request).expect("tight max_response_bytes MUST NOT error");
        assert_eq!(response.disposition, WrapperDisposition::Rejected, "{response:?}");
        assert_eq!(response.bypass_class, Some(WrapperBypassClass::PolicyRejected));
        assert_eq!(response.reason_codes, vec![ARTIFACT_ENTROPY_LEAK_REASON_CODE.to_string()]);
        assert_eq!(response.compiler_status, EXIT_PROTOCOL_FAILURE);
        assert!(!response.artifact_commit_complete);
        assert!(
            validate_wrapper_response(&response, 1_024).is_ok(),
            "response must strictly respect policy.max_response_bytes=1024"
        );
        assert!(!app_out.join("tight_resp_bin").exists());
        let probe_stage = harness.root.path().join("probe-tight-miss");
        let cache_probe = harness
            .context
            .cache
            .restore_blocking(&manifest.input.action, &probe_stage, &harness.context.local_policy)
            .unwrap();
        assert_ne!(cache_probe.disposition, crunch_rust_cache::CACHE_DISPOSITION_HIT);

        // Verify partial line fitting in `append_bounded_diagnostic_lines`: retains line 1 when
        // line 1 fits and stops cleanly before line 2 would exceed the response byte budget.
        let mut partial = response;
        partial.stderr = format!("mantle-rustc-wrapper:rejected:{ARTIFACT_ENTROPY_LEAK_REASON_CODE}\n").into_bytes();
        let line1 = "mantle-rustc-wrapper:dwarf-leak:artifact=a:section=.debug_str:offset=0:prefix=/tmp/:path=/tmp/a";
        let line2 = "mantle-rustc-wrapper:dwarf-leak:artifact=b:section=.debug_str:offset=9:prefix=/tmp/:path=/tmp/b";
        let mut one_line = partial.clone();
        one_line.stderr.extend_from_slice(line1.as_bytes());
        one_line.stderr.push(b'\n');
        let one_line_budget = u64::try_from(serde_json::to_vec(&one_line).unwrap().len()).unwrap();
        append_bounded_diagnostic_lines(&mut partial, &format!("{line1}\n{line2}\n"), one_line_budget);
        assert!(validate_wrapper_response(&partial, one_line_budget).is_ok());
        let partial_stderr = String::from_utf8_lossy(&partial.stderr);
        assert!(partial_stderr.contains(line1));
        assert!(!partial_stderr.contains(line2));
    }

    #[test]
    fn fail_open_falls_back_to_direct_rustc_on_output_count_invalid_while_fail_closed_exits_70() {
        let root = Builder::new().prefix("mantle-rustc-wrapper-fail-open-").tempdir().unwrap();
        let src = root.path().join("hello.rs");
        fs::write(&src, "pub fn answer() -> u32 { 42 }\n").unwrap();

        let rustc_path = find_test_executable("rustc");
        let bwrap_path = root.path().join("fake-bwrap");
        fs::write(&bwrap_path, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bwrap_path, fs::Permissions::from_mode(0o700)).unwrap();
        let bwrap_b3 = hash_file_bounded(&bwrap_path, MAX_POLICY_BYTES).unwrap();

        let mut base_policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "fail-open-dogfood-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::LocalReadWrite,
            failure_mode: WrapperFailureMode::FailOpen,
            socket_path: root.path().join("missing-daemon.sock").to_string_lossy().into_owned(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots: vec![root.path().to_string_lossy().into_owned()],
            writable_roots: vec![root.path().to_string_lossy().into_owned()],
            allowed_environment: vec!["PATH".to_string()],
            effects: crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            },
            limits: crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: 30_000,
                stdout_bytes: 65_536,
                stderr_bytes: 65_536,
                artifact_bytes: 16 * 1024 * 1024,
            },
            max_request_bytes: 1_048_576,
            max_response_bytes: 1_048_576,
            max_concurrency: 1,
            sandbox_program: bwrap_path.to_string_lossy().into_owned(),
            sandbox_program_blake3: bwrap_b3,
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: true,
            local_writes_enabled: true,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: false,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: false,
            synthesize_cargo_contracts: false,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&base_policy).unwrap();

        let out_open = root.path().join("out-open");
        let out_closed = root.path().join("out-closed");
        fs::create_dir_all(&out_open).unwrap();
        fs::create_dir_all(&out_closed).unwrap();

        let make_args = |out_dir: &Path| -> Vec<OsString> {
            vec![
                OsString::from("--crate-name"),
                OsString::from("fail_open_probe"),
                OsString::from("--crate-type"),
                OsString::from("lib"),
                OsString::from("--emit=dep-info,metadata,link"),
                OsString::from("--out-dir"),
                out_dir.as_os_str().to_os_string(),
                src.as_os_str().to_os_string(),
            ]
        };

        let compiler_os = rustc_path.into_os_string();
        let open_args = make_args(&out_open);
        let open_strings = os_strings_to_strings(&open_args).unwrap();

        // Confirm explicit strict manifest-only mode (`synthesize_cargo_contracts: false`) rejects
        // manifestless invocations with `rustc-wrapper-manifest-missing` (not a bogus
        // `rustc-wrapper-output-count-invalid`).
        let req_err = build_client_request(&base_policy, &compiler_os, open_strings.clone())
            .expect_err("strict manifest-only policy must reject manifestless invocation");
        assert_eq!(req_err.to_string(), "rustc-wrapper-manifest-missing");

        // With `synthesize_cargo_contracts: true` (the default for standard policy JSON), the
        // exact same Cargo `--emit=dep-info,metadata,link` invocation succeeds cleanly with 3 contracts.
        let mut synth_policy = base_policy.clone();
        synth_policy.synthesize_cargo_contracts = true;
        let synth_req = build_client_request(&synth_policy, &compiler_os, open_strings)
            .expect("Cargo multi-emit invocation must synthesize deterministic output contracts");
        assert_eq!(synth_req.input.output_contracts.len(), 3);

        // Under FailOpen, strict manifest-only wrapper MUST fall open cleanly to direct rustc (exit 0) and
        // emit outputs.
        let open_status = run_wrapper_with_loaded_policy(&base_policy, &compiler_os, &open_args)
            .expect("FailOpen must not abort with protocol error");
        assert_eq!(open_status, 0, "FailOpen must execute direct rustc and exit 0");
        assert!(out_open.join("libfail_open_probe.rlib").is_file(), "direct rustc must emit rlib");

        // Under FailClosed, the exact same invocation MUST exit 70 without running rustc.
        base_policy.failure_mode = WrapperFailureMode::FailClosed;
        validate_wrapper_policy(&base_policy).unwrap();
        let closed_args = make_args(&out_closed);
        let closed_status = run_wrapper_with_loaded_policy(&base_policy, &compiler_os, &closed_args)
            .expect("FailClosed returns exit status 70");
        assert_eq!(closed_status, EXIT_PROTOCOL_FAILURE);
        assert!(!out_closed.join("libfail_open_probe.rlib").exists(), "FailClosed must never execute direct rustc");
    }

    #[test]
    fn policy_symlink_loader_rejects_untrusted_symlinks_and_allows_only_root_nix_store_targets() {
        let root = Builder::new().prefix("mantle-rustc-wrapper-policy-sym-").tempdir().unwrap();
        let target = root.path().join("real-policy.json");
        let link = root.path().join("link-policy.json");
        fs::write(&target, b"{}").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        // 1. Direct non-root symlink MUST fail closed with ELOOP.
        let err = read_policy_file_bounded(&link, MAX_POLICY_BYTES, "wrapper-policy")
            .expect_err("untrusted policy symlink must be rejected");
        assert!(err.to_string().contains("open-wrapper-policy"), "unexpected error: {err}");

        // 2. User-owned symlink parent pointing into a directory (Attack 1: parent swap TOCTOU) MUST fail
        //    closed even if the final component is a symlink.
        let real_dir = root.path().join("real-dir");
        fs::create_dir_all(&real_dir).unwrap();
        let inner_target = real_dir.join("policy-target.json");
        let inner_link = real_dir.join("policy.json");
        fs::write(&inner_target, b"{}").unwrap();
        std::os::unix::fs::symlink(&inner_target, &inner_link).unwrap();
        let parent_link = root.path().join("evil-parent");
        std::os::unix::fs::symlink(&real_dir, &parent_link).unwrap();
        let via_parent_link = parent_link.join("policy.json");
        let parent_err = read_policy_file_bounded(&via_parent_link, MAX_POLICY_BYTES, "wrapper-policy")
            .expect_err("user-owned symlink parent must be rejected");
        assert!(parent_err.to_string().contains("open-wrapper-policy"), "unexpected error: {parent_err}");

        // Also test user-owned symlink parent pointing directly at `/etc/kiln` when present on host.
        if Path::new("/etc/kiln/mantle-rust-cache-policy.json").symlink_metadata().is_ok() {
            let etc_evil_parent = root.path().join("evil-etc-kiln");
            std::os::unix::fs::symlink("/etc/kiln", &etc_evil_parent).unwrap();
            let err = read_policy_file_bounded(
                &etc_evil_parent.join("mantle-rust-cache-policy.json"),
                MAX_POLICY_BYTES,
                "wrapper-policy",
            )
            .expect_err("user-owned symlink parent to /etc/kiln must be rejected");
            assert!(err.to_string().contains("open-wrapper-policy"), "unexpected error: {err}");
        }

        // 3. Mid-chain user-owned symlink (link1 -> mid_dir_link -> real_dir/policy.json) MUST fail closed.
        let mid_dir_link = root.path().join("mid-dir-link");
        std::os::unix::fs::symlink(&real_dir, &mid_dir_link).unwrap();
        let outer_link = root.path().join("outer-chain.json");
        std::os::unix::fs::symlink(mid_dir_link.join("policy.json"), &outer_link).unwrap();
        let chain_err = read_policy_file_bounded(&outer_link, MAX_POLICY_BYTES, "wrapper-policy")
            .expect_err("mid-chain user-owned symlink must be rejected");
        assert!(chain_err.to_string().contains("open-wrapper-policy"), "unexpected error: {chain_err}");

        // 4. Relative policy path on ELOOP fallback MUST fail closed.
        let rel_direct_err = open_trusted_nixos_store_policy_file(Path::new("relative-policy.json"), "open-policy")
            .expect_err("relative policy path must be rejected on ELOOP fallback");
        assert!(rel_direct_err.to_string().contains("open-policy"), "unexpected error: {rel_direct_err}");

        // Construct a real relative path reaching `link` from cwd without mutating process cwd.
        let cwd = std::env::current_dir().unwrap();
        let mut rel_to_link = PathBuf::new();
        for component in cwd.components() {
            if matches!(component, Component::Normal(_)) {
                rel_to_link.push("..");
            }
        }
        for component in link.components() {
            if let Component::Normal(seg) = component {
                rel_to_link.push(seg);
            }
        }
        assert!(!rel_to_link.is_absolute());
        let rel_err = read_policy_file_bounded(&rel_to_link, MAX_POLICY_BYTES, "wrapper-policy")
            .expect_err("relative symlink policy path must fail closed");
        assert!(rel_err.to_string().contains("open-wrapper-policy"), "unexpected error: {rel_err}");

        // 5. Pure predicate checks for ancestor directory trust, final regular file trust, and symlink
        //    target resolution.
        assert!(is_trusted_policy_ancestor_dir(Path::new("/"), 0, 0o755));
        assert!(is_trusted_policy_ancestor_dir(Path::new("/etc"), 0, 0o755));
        assert!(is_trusted_policy_ancestor_dir(Path::new("/nix/store"), 0, 0o1775));
        assert!(is_trusted_policy_ancestor_dir(Path::new("/mantle/store"), 0, 0o1775));
        assert!(!is_trusted_policy_ancestor_dir(Path::new("/nix/store"), 0, 0o0775));
        assert!(!is_trusted_policy_ancestor_dir(Path::new("/mantle/store"), 0, 0o0775));
        assert!(!is_trusted_policy_ancestor_dir(Path::new("/nix/store"), 0, 0o1777));
        assert!(!is_trusted_policy_ancestor_dir(Path::new("/mantle/store"), 0, 0o1777));
        assert!(!is_trusted_policy_ancestor_dir(Path::new("/etc"), 0, 0o775));
        assert!(!is_trusted_policy_ancestor_dir(Path::new("/tmp"), 0, 0o1777));
        assert!(!is_trusted_policy_ancestor_dir(Path::new("/etc"), 1000, 0o755));

        let valid_store_file =
            Path::new("/nix/store/yw9n301i60a5w9yan3rc1ghxj8sij7yk-kiln-mantle-rust-cache-policy.json");
        let valid_mantle_store_file =
            Path::new("/mantle/store/yw9n301i60a5w9yan3rc1ghxj8sij7yk-kiln-mantle-rust-cache-policy.json");
        assert!(is_trusted_policy_regular_file(valid_store_file, 0, libc::S_IFREG | 0o444));
        assert!(is_trusted_policy_regular_file(valid_mantle_store_file, 0, libc::S_IFREG | 0o444));
        assert!(!is_trusted_policy_regular_file(valid_mantle_store_file, 1000, libc::S_IFREG | 0o444));
        assert!(!is_trusted_policy_regular_file(valid_store_file, 1000, libc::S_IFREG | 0o444));
        assert!(!is_trusted_policy_regular_file(valid_store_file, 0, libc::S_IFREG | 0o664));
        assert!(!is_trusted_policy_regular_file(valid_store_file, 0, libc::S_IFREG | 0o646));
        assert!(!is_trusted_policy_regular_file(valid_store_file, 0, libc::S_IFLNK | 0o444));
        assert!(!is_trusted_policy_regular_file(Path::new("/etc/policy.json"), 0, libc::S_IFREG | 0o444));

        // Relative symlink target resolution & `..` escape rejection.
        let parent_etc_kiln = vec![OsString::from("etc"), OsString::from("kiln")];
        let resolved_rel = resolve_symlink_target_components(
            &parent_etc_kiln,
            OsStr::new("../static/kiln/mantle-rust-cache-policy.json"),
            &VecDeque::new(),
        )
        .expect("relative symlink within /etc must resolve");
        assert_eq!(
            resolved_rel,
            VecDeque::from(vec![
                OsString::from("etc"),
                OsString::from("static"),
                OsString::from("kiln"),
                OsString::from("mantle-rust-cache-policy.json"),
            ]),
        );
        assert!(
            resolve_symlink_target_components(&parent_etc_kiln, OsStr::new("../../../etc/shadow"), &VecDeque::new(),)
                .is_none(),
            "relative symlink escaping past / must be rejected",
        );

        // Pure predicate checks for NixOS root-owned /nix/store/ policy targets.
        assert!(is_allowed_nixos_store_policy_target(valid_store_file, 0));
        assert!(!is_allowed_nixos_store_policy_target(valid_store_file, 1000));
        for rejected in [
            "/nix/store/",
            "/nix/store/.",
            "/nix/store//",
            "/nix/store/./foo",
            "/nix/store/abc/../etc/passwd",
            "/tmp/policy.json",
            "/etc/shadow",
        ] {
            assert!(
                !is_allowed_nixos_store_policy_target(Path::new(rejected), 0),
                "policy target {rejected:?} must be rejected",
            );
        }
    }

    #[test]
    fn output_rewrite_preserves_search_paths_and_externs_while_rewriting_out_dir_and_emit() {
        let deps_dir = "/work/target/debug/deps";
        let contracts = vec![
            WrapperOutputContract {
                staged_relative_path: "custom.d".to_string(),
                destination_path: format!("{deps_dir}/custom.d"),
                kind: WrapperArtifactKind::File,
                max_bytes: 1_048_576,
                executable: false,
            },
            WrapperOutputContract {
                staged_relative_path: "libapp.rlib".to_string(),
                destination_path: format!("{deps_dir}/libapp.rlib"),
                kind: WrapperArtifactKind::File,
                max_bytes: 1_048_576,
                executable: false,
            },
            WrapperOutputContract {
                staged_relative_path: "libapp.rmeta".to_string(),
                destination_path: format!("{deps_dir}/libapp.rmeta"),
                kind: WrapperArtifactKind::File,
                max_bytes: 1_048_576,
                executable: false,
            },
        ];
        let arguments = vec![
            "--crate-name".to_string(),
            "app".to_string(),
            "-L".to_string(),
            deps_dir.to_string(),
            "-L".to_string(),
            format!("dependency={deps_dir}"),
            "--extern".to_string(),
            format!("dep={deps_dir}/libdep.rlib"),
            "--sysroot".to_string(),
            deps_dir.to_string(),
            format!("--emit=dep-info={deps_dir}/custom.d,metadata,link"),
            "--out-dir".to_string(),
            deps_dir.to_string(),
            "/work/src/lib.rs".to_string(),
        ];
        let rewritten =
            rewrite_output_arguments(&arguments, &contracts, "/work", Path::new(CANONICAL_SANDBOX_STAGE_ROOT))
                .expect("multi-emit output arguments must rewrite cleanly");
        assert_eq!(rewritten[2], "-L");
        assert_eq!(rewritten[3], deps_dir, "bare `-L <deps_dir>` MUST NOT be rewritten");
        assert_eq!(rewritten[4], "-L");
        assert_eq!(rewritten[5], format!("dependency={deps_dir}"), "`-L dependency=` MUST NOT be rewritten");
        assert_eq!(rewritten[6], "--extern");
        assert_eq!(rewritten[7], format!("dep={deps_dir}/libdep.rlib"), "`--extern` MUST NOT be rewritten");
        assert_eq!(rewritten[8], "--sysroot");
        assert_eq!(rewritten[9], deps_dir, "`--sysroot` MUST NOT be rewritten");
        assert_eq!(rewritten[10], "--emit=dep-info=/mantle-out/custom.d,metadata,link");
        assert_eq!(rewritten[11], "--out-dir");
        assert_eq!(rewritten[12], CANONICAL_SANDBOX_STAGE_ROOT);
        assert_eq!(rewritten[13], "/work/src/lib.rs");

        // Relative `--out-dir` and `--emit=dep-info=<rel>` normalize cleanly against working_directory.
        let relative_args = vec![
            "--crate-name".to_string(),
            "app".to_string(),
            "--emit=dep-info=target/debug/deps/custom.d,metadata,link".to_string(),
            "--out-dir".to_string(),
            "target/debug/deps".to_string(),
            "src/lib.rs".to_string(),
        ];
        let rel_rewritten =
            rewrite_output_arguments(&relative_args, &contracts, "/work", Path::new(CANONICAL_SANDBOX_STAGE_ROOT))
                .expect("relative output flags must normalize and rewrite cleanly");
        assert_eq!(rel_rewritten[2], "--emit=dep-info=/mantle-out/custom.d,metadata,link");
        assert_eq!(rel_rewritten[4], CANONICAL_SANDBOX_STAGE_ROOT);

        // Negative: unmatched `--emit=dep-info=/tmp/escape.d` MUST fail closed.
        let escape_emit = vec![
            "--out-dir".to_string(),
            deps_dir.to_string(),
            "--emit=dep-info=/tmp/escape.d,link".to_string(),
            "/work/src/lib.rs".to_string(),
        ];
        let emit_err =
            rewrite_output_arguments(&escape_emit, &contracts, "/work", Path::new(CANONICAL_SANDBOX_STAGE_ROOT))
                .unwrap_err();
        assert!(
            matches!(emit_err, Error::Policy(ref code) if code == "rustc-wrapper-emit-path-unmatched"),
            "{emit_err:?}"
        );

        // Negative: unmatched `-o /tmp/escape` alongside valid `--out-dir` MUST fail closed.
        let escape_o = vec![
            "--out-dir".to_string(),
            deps_dir.to_string(),
            "-o".to_string(),
            "/tmp/escape".to_string(),
            "/work/src/lib.rs".to_string(),
        ];
        let o_err = rewrite_output_arguments(&escape_o, &contracts, "/work", Path::new(CANONICAL_SANDBOX_STAGE_ROOT))
            .unwrap_err();
        assert!(
            matches!(o_err, Error::Policy(ref code) if code == "rustc-wrapper-output-file-unmatched"),
            "{o_err:?}"
        );

        // Negative: duplicate mismatched `--out-dir` MUST fail closed.
        let dup_out_dir = vec![
            "--out-dir".to_string(),
            deps_dir.to_string(),
            "--out-dir".to_string(),
            "/tmp/other".to_string(),
            "/work/src/lib.rs".to_string(),
        ];
        let dup_err =
            rewrite_output_arguments(&dup_out_dir, &contracts, "/work", Path::new(CANONICAL_SANDBOX_STAGE_ROOT))
                .unwrap_err();
        assert!(
            matches!(dup_err, Error::Policy(ref code) if code == "rustc-wrapper-out-dir-unmatched"),
            "{dup_err:?}"
        );
    }

    #[test]
    fn atomic_replace_commit_overwrites_regular_files_and_rejects_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let out_dir = root.path().join("deps");
        let stage = root.path().join("stage");
        fs::create_dir_all(&out_dir).unwrap();
        fs::create_dir_all(&stage).unwrap();

        let rlib_dest = out_dir.join("libdemo.rlib");
        let dep_dest = out_dir.join("demo.d");
        fs::write(&rlib_dest, b"old-rlib-bytes").unwrap();
        fs::write(&dep_dest, b"old-dep-bytes").unwrap();
        fs::write(stage.join("libdemo.rlib"), b"new-rlib-bytes").unwrap();
        fs::write(stage.join("demo.d"), b"/mantle-out/demo.d: /src/lib.rs\n/mantle-out/libdemo.rlib: /src/lib.rs\n")
            .unwrap();

        let contracts = vec![
            WrapperOutputContract {
                staged_relative_path: "demo.d".to_string(),
                destination_path: dep_dest.display().to_string(),
                kind: WrapperArtifactKind::File,
                max_bytes: 1_048_576,
                executable: false,
            },
            WrapperOutputContract {
                staged_relative_path: "libdemo.rlib".to_string(),
                destination_path: rlib_dest.display().to_string(),
                kind: WrapperArtifactKind::File,
                max_bytes: 1_048_576,
                executable: false,
            },
        ];
        commit_staged_outputs_with_policy(&stage, &contracts, true).unwrap();
        assert_eq!(fs::read(&rlib_dest).unwrap(), b"new-rlib-bytes");
        let relocalized_d = fs::read_to_string(&dep_dest).unwrap();
        assert!(relocalized_d.contains(&format!("{}/demo.d: /src/lib.rs", out_dir.display())));
        assert!(relocalized_d.contains(&format!("{}/libdemo.rlib: /src/lib.rs", out_dir.display())));
        assert!(!relocalized_d.contains(CANONICAL_SANDBOX_STAGE_ROOT));

        // Symlink destination MUST be rejected even when replace_existing == true.
        let secret = root.path().join("secret-target");
        fs::write(&secret, b"untouched").unwrap();
        let symlink_dest = out_dir.join("symlinked.rlib");
        std::os::unix::fs::symlink(&secret, &symlink_dest).unwrap();
        fs::write(stage.join("symlinked.rlib"), b"attacker-bytes").unwrap();
        let symlink_contract = WrapperOutputContract {
            staged_relative_path: "symlinked.rlib".to_string(),
            destination_path: symlink_dest.display().to_string(),
            kind: WrapperArtifactKind::File,
            max_bytes: 1_048_576,
            executable: false,
        };
        let err = commit_staged_outputs_with_policy(&stage, &[symlink_contract], true).unwrap_err();
        assert!(
            matches!(err, Error::Policy(ref code) if code == "rustc-wrapper-output-destination-symlink-rejected"),
            "{err:?}"
        );
        assert_eq!(fs::read(&secret).unwrap(), b"untouched");
    }

    #[test]
    fn oversized_wrapper_and_slot_frames_and_late_schema_are_rejected_fail_closed() {
        // 1. Oversized WrapperRequest exceeding policy max_request_bytes (16 KiB) rejected before full
        //    read.
        let tight_wrapper_limit: u64 = 16_384;
        let mut oversized_wrapper_payload =
            format!("{{\"schema\":\"{WRAPPER_REQUEST_SCHEMA}\",\"padding\":\"").into_bytes();
        oversized_wrapper_payload.resize(32_768, b'x');
        oversized_wrapper_payload.extend_from_slice(b"\"}");
        let mut wire = (oversized_wrapper_payload.len() as u64).to_be_bytes().to_vec();
        wire.extend_from_slice(&oversized_wrapper_payload);
        let mut cursor = std::io::Cursor::new(wire);
        let err =
            read_dispatched_frame(&mut cursor, tight_wrapper_limit, slots::SLOT_FRAME_BYTES, cc::MAX_CC_FRAME_BYTES)
                .unwrap_err();
        assert!(matches!(err, Error::Bound(ref code) if code == "rustc-wrapper-frame-size-invalid"), "{err:?}");
        assert!(
            cursor.position() <= (FRAME_PREFIX_BYTES + FRAME_SCHEMA_PREFIX_SCAN_BYTES) as u64,
            "oversized wrapper frame must be rejected after reading <= 4 KiB header, read {} bytes",
            cursor.position()
        );

        // 2. Oversized SlotAcquireRequest (> 4 KiB) rejected fail-closed.
        let mut oversized_slot_payload =
            format!("{{\"schema\":\"{}\",\"build_id\":\"", slots::SLOT_ACQUIRE_SCHEMA).into_bytes();
        oversized_slot_payload.resize(8_192, b'a');
        oversized_slot_payload.extend_from_slice(b"\"}");
        let mut slot_wire = (oversized_slot_payload.len() as u64).to_be_bytes().to_vec();
        slot_wire.extend_from_slice(&oversized_slot_payload);
        let mut slot_cursor = std::io::Cursor::new(slot_wire);
        let slot_err = read_dispatched_frame(
            &mut slot_cursor,
            crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            slots::SLOT_FRAME_BYTES,
            cc::MAX_CC_FRAME_BYTES,
        )
        .unwrap_err();
        assert!(
            matches!(slot_err, Error::Bound(ref code) if code == "rustc-wrapper-frame-size-invalid"),
            "{slot_err:?}"
        );

        // 3. Adversarial > 4 KiB frame pushing "schema" past the 4 KiB prefix is rejected before full
        //    allocation.
        let mut late_schema = b"{\"pad\":\"".to_vec();
        late_schema.resize(16_384, b'z');
        late_schema.extend_from_slice(format!("\",\"schema\":\"{WRAPPER_REQUEST_SCHEMA}\"}}").as_bytes());
        let mut late_wire = (late_schema.len() as u64).to_be_bytes().to_vec();
        late_wire.extend_from_slice(&late_schema);
        let mut late_cursor = std::io::Cursor::new(late_wire);
        let late_err = read_dispatched_frame(
            &mut late_cursor,
            crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            slots::SLOT_FRAME_BYTES,
            cc::MAX_CC_FRAME_BYTES,
        )
        .unwrap_err();
        assert!(
            matches!(late_err, Error::Bound(ref code) if code == "rustc-wrapper-frame-schema-prefix-invalid"),
            "{late_err:?}"
        );
    }

    #[test]
    fn bwrap_sandbox_drops_root_uid_and_masks_dev_random_and_urandom() {
        const ARTIFACT_LIMIT_BYTES: u64 = 1_048_576;
        const EXECUTABLE_LIMIT_BYTES: u64 = crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES;
        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_str().unwrap().to_string();
        let work_root = root.path().join("work");
        let stage_root = root.path().join("stage");
        fs::create_dir_all(&work_root).unwrap();
        fs::create_dir_all(&stage_root).unwrap();
        let bwrap_path = find_test_executable(BWRAP_BASENAME);
        let bwrap_digest = hash_file_bounded(&bwrap_path, ARTIFACT_LIMIT_BYTES).unwrap();
        let shell_path = fs::canonicalize(find_test_executable("sh")).unwrap();
        let shell_digest = hash_file_bounded(&shell_path, EXECUTABLE_LIMIT_BYTES).unwrap();
        let mut readable_roots = vec!["/nix/store".to_string(), root_text.clone()];
        readable_roots.sort();
        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "bwrap-determinism-hardening-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::Off,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots,
            writable_roots: vec![root_text.clone()],
            allowed_environment: Vec::new(),
            effects: crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            },
            limits: crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: 5_000,
                stdout_bytes: 4_096,
                stderr_bytes: 4_096,
                artifact_bytes: ARTIFACT_LIMIT_BYTES,
            },
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: bwrap_path.display().to_string(),
            sandbox_program_blake3: bwrap_digest.clone(),
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: false,
            local_writes_enabled: false,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: false,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: false,
            synthesize_cargo_contracts: false,
            allow_cc_client_publish_multi_uid: false,
        };
        let probe_args = vec![
            "-c".to_string(),
            "read -r ur < /dev/urandom; read -r rn < /dev/random; printf 'ur=%s|rn=%s|out_exists=%s' \"$ur\" \"$rn\" \"$(test -d /mantle-out && echo yes)\" > /mantle-out/probe.txt".to_string(),
        ];
        let request = seal_wrapper_request(WrapperRequestInput {
            manifest_path: None,
            expected_manifest_ref: None,
            real_compiler_path: shell_path.display().to_string(),
            arguments: probe_args.clone(),
            admitted_environment: BTreeMap::new(),
            working_directory: work_root.display().to_string(),
            output_contracts: vec![WrapperOutputContract {
                staged_relative_path: "probe.txt".to_string(),
                destination_path: work_root.join("probe.txt").display().to_string(),
                kind: WrapperArtifactKind::File,
                max_bytes: ARTIFACT_LIMIT_BYTES,
                executable: false,
            }],
        })
        .unwrap();
        let declared_inputs = vec![
            DeclaredInput {
                role: "compiler".to_string(),
                path: shell_path.display().to_string(),
                kind: DeclaredInputKind::File,
                digest_blake3: shell_digest,
            },
            DeclaredInput {
                role: "sysroot".to_string(),
                path: "/nix/store".to_string(),
                kind: DeclaredInputKind::Directory,
                digest_blake3: bwrap_digest,
            },
        ];
        let cmd = sandbox_command(&policy, &request, &declared_inputs, &stage_root, &probe_args).unwrap();
        let cmd_args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(cmd_args.windows(2).any(|w| w == ["--uid", CANONICAL_SANDBOX_UID]));
        assert!(!cmd_args.windows(2).any(|w| w == ["--uid", "0"]), "bwrap must not map --uid 0");
        assert!(cmd_args.windows(3).any(|w| w == ["--dev-bind", "/dev/null", "/dev/random"]));
        assert!(cmd_args.windows(3).any(|w| w == ["--dev-bind", "/dev/null", "/dev/urandom"]));
        assert!(cmd_args.windows(3).any(|w| {
            w[0] == "--bind" && w[1] == stage_root.to_string_lossy() && w[2] == CANONICAL_SANDBOX_STAGE_ROOT
        }));

        let options = DaemonOptions {
            policy_path: write_policy_fixture(root.path(), &policy),
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };
        let context = open_daemon_context(&options).unwrap();
        let output = execute_compiler(&context, &request, &declared_inputs, &stage_root, &probe_args).unwrap();
        assert_eq!(output.status, 0, "stderr={}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(fs::read_to_string(stage_root.join("probe.txt")).unwrap(), "ur=|rn=|out_exists=yes");
    }

    #[test]
    fn daemon_rejects_flag_or_cfg_mutation_reusing_action_ref_fail_closed() {
        let mut harness = EarlyCutoffDaemonHarness::new("action-binding-fail-closed-v1");
        let dep_src = harness.root.path().join("dep.rs");
        let app_src = harness.root.path().join("app.rs");
        let dep_out = harness.root.path().join("dep-out");
        let app_out = harness.root.path().join("app-out");
        fs::write(&dep_src, "pub fn dep_fn(x: i32) -> i32 { x + 1 }\n").unwrap();
        fs::write(&app_src, "pub fn app_fn(x: i32) -> i32 { dep::dep_fn(x) }\n").unwrap();
        let (_dep_rmeta, dep_rlib) = harness.compile_upstream_dep(&dep_src, &dep_out, 1);

        let (base_manifest, base_request) = harness.build_request_and_manifest(&DownstreamBuildSpec {
            crate_name: "bound_demo",
            crate_type: "lib",
            target_kind: "lib",
            emit: "link",
            extra_args: &["-C", "opt-level=0"],
            src_path: &app_src,
            dep_extern_path: &dep_rlib,
            out_dir: &app_out,
            output_filename: "libbound_demo.rlib",
            executable: false,
        });
        let first = handle_request(&harness.context, &base_request).unwrap();
        assert_eq!(first.disposition, WrapperDisposition::Compiled, "{first:?}");
        assert_eq!(first.compiler_status, 0);

        // Attempt to forge a manifest with `-C opt-level=3` while keeping the EXACT SAME `action` /
        // `action_ref`.
        let mut forged_args = base_request.input.arguments.clone();
        for arg in &mut forged_args {
            if arg == "opt-level=0" {
                *arg = "opt-level=3".to_string();
            }
        }
        let mut forged_manifest_input = base_manifest.input.clone();
        forged_manifest_input.arguments_blake3 = arguments_identity_blake3(&forged_args).unwrap();
        assert!(
            seal_wrapper_manifest(forged_manifest_input.clone()).is_err(),
            "sealing a manifest with mutated -C opt-level and reused action_ref MUST fail closed"
        );
        // Even if written raw to disk bypassing `seal_wrapper_manifest`, daemon MUST reject fail-closed.
        let forged_manifest = WrapperInvocationManifest {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_MANIFEST_SCHEMA.to_string(),
            manifest_ref: base_manifest.manifest_ref.clone(),
            input: forged_manifest_input,
        };
        let forged_manifest_path = harness.root.path().join("forged-manifest.json");
        fs::write(&forged_manifest_path, serde_json::to_vec(&forged_manifest).unwrap()).unwrap();
        let mut forged_req_input = base_request.input.clone();
        forged_req_input.arguments = forged_args;
        forged_req_input.manifest_path = Some(forged_manifest_path.display().to_string());
        forged_req_input.expected_manifest_ref = Some(forged_manifest.manifest_ref.clone());
        let forged_req = seal_wrapper_request(forged_req_input).unwrap();
        fs::remove_file(app_out.join("libbound_demo.rlib")).unwrap();
        let err = handle_request(&harness.context, &forged_req).unwrap_err();
        assert!(
            matches!(err, Error::Core(ref code) if code == "rustc-wrapper-manifest-arguments-binding-invalid"),
            "{err:?}"
        );
        assert!(!app_out.join("libbound_demo.rlib").exists());
    }

    #[test]
    fn real_cargo_multi_emit_bwrap_miss_then_hit_over_existing_outputs_with_dep_info_relocalization_and_manifestless_mode()
     {
        const ARTIFACT_LIMIT_BYTES: u64 = 64 * 1024 * 1024;
        const EXECUTABLE_LIMIT_BYTES: u64 = crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES;
        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_str().unwrap().to_string();
        let work_dir = root.path().join("work");
        let src_dir = work_dir.join("src");
        let deps_dir = work_dir.join("target/debug/deps");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&deps_dir).unwrap();

        let bwrap_path = find_test_executable(BWRAP_BASENAME);
        let bwrap_digest = hash_file_bounded(&bwrap_path, ARTIFACT_LIMIT_BYTES).unwrap();
        let rustc_path = fs::canonicalize(find_test_executable("rustc")).unwrap();
        let rustc_text = rustc_path.to_str().unwrap().to_string();
        let rustc_digest = hash_file_bounded(&rustc_path, EXECUTABLE_LIMIT_BYTES).unwrap();

        // Pre-compile an upstream dependency `dep` directly into `deps_dir` (exact Cargo layout:
        // `-L <deps_dir>` AND `--out-dir <deps_dir>` share the same directory!).
        let dep_src = src_dir.join("dep.rs");
        fs::write(&dep_src, "pub fn dep_value() -> u32 { 41 }\n").unwrap();
        let dep_status = Command::new(&rustc_path)
            .args([
                "--crate-name",
                "dep",
                "--crate-type",
                "lib",
                "--emit=metadata,link",
                "--out-dir",
                deps_dir.to_str().unwrap(),
                dep_src.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(dep_status.success());
        let dep_rlib = deps_dir.join("libdep.rlib");
        let dep_rlib_digest = hash_file_bounded(&dep_rlib, ARTIFACT_LIMIT_BYTES).unwrap();

        let app_src = src_dir.join("lib.rs");
        fs::write(&app_src, "pub fn answer() -> u32 { dep::dep_value() + 1 }\n").unwrap();
        let app_src_digest = hash_file_bounded(&app_src, ARTIFACT_LIMIT_BYTES).unwrap();

        let mut readable_roots = vec!["/nix/store".to_string(), root_text.clone()];
        readable_roots.sort();
        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "cargo-multi-emit-bwrap-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::LocalReadWrite,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots,
            writable_roots: vec![root_text.clone()],
            allowed_environment: Vec::new(),
            effects: crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            },
            limits: crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: 30_000,
                stdout_bytes: 65_536,
                stderr_bytes: 65_536,
                artifact_bytes: ARTIFACT_LIMIT_BYTES,
            },
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: bwrap_path.display().to_string(),
            sandbox_program_blake3: bwrap_digest.clone(),
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: true,
            local_writes_enabled: true,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: true,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: true,
            synthesize_cargo_contracts: true,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();

        let options = DaemonOptions {
            policy_path: write_policy_fixture(root.path(), &policy),
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };
        let context = open_daemon_context(&options).unwrap();

        // === Part A: Explicit Manifest Multi-Emit (`--emit=dep-info,metadata,link`) in real bwrap ===
        let arguments = vec![
            "--crate-name".to_string(),
            "cargo_demo".to_string(),
            "--crate-type".to_string(),
            "lib".to_string(),
            "--emit=dep-info,metadata,link".to_string(),
            "-C".to_string(),
            "extra-filename=-feed01".to_string(),
            "-L".to_string(),
            deps_dir.display().to_string(),
            "--extern".to_string(),
            format!("dep={}", dep_rlib.display()),
            "--out-dir".to_string(),
            deps_dir.display().to_string(),
            app_src.display().to_string(),
        ];
        let output_contracts =
            synthesize_cargo_output_contracts(&arguments, work_dir.to_str().unwrap(), ARTIFACT_LIMIT_BYTES).unwrap();
        assert_eq!(output_contracts.len(), 3);

        let declared_inputs = vec![
            DeclaredInput {
                role: "compiler".to_string(),
                path: rustc_text.clone(),
                kind: DeclaredInputKind::File,
                digest_blake3: rustc_digest.clone(),
            },
            DeclaredInput {
                role: "extern".to_string(),
                path: dep_rlib.display().to_string(),
                kind: DeclaredInputKind::File,
                digest_blake3: dep_rlib_digest,
            },
            DeclaredInput {
                role: "source".to_string(),
                path: app_src.display().to_string(),
                kind: DeclaredInputKind::File,
                digest_blake3: app_src_digest,
            },
            DeclaredInput {
                role: "sysroot".to_string(),
                path: rustc_text.clone(),
                kind: DeclaredInputKind::File,
                digest_blake3: rustc_digest,
            },
        ];
        let arguments_blake3 = arguments_identity_blake3(&arguments).unwrap();
        let action = canonical_wrapper_action(
            crunch_rust_cache_core::RustUnitActionInput {
                unit_id: "cargo-demo".to_string(),
                package_id: "cargo-demo-0.1.0".to_string(),
                crate_name: "cargo_demo".to_string(),
                target_kind: "lib".to_string(),
                execution_kind: "target".to_string(),
                host_triple: early_cutoff::default_host_target_triple().to_string(),
                target_triple: early_cutoff::default_host_target_triple().to_string(),
                profile: "debug".to_string(),
                mode: "build".to_string(),
                features: Vec::new(),
                source_digest_blake3: declared_inputs
                    .iter()
                    .find(|i| i.role == "source")
                    .unwrap()
                    .digest_blake3
                    .clone(),
                compiler_digest_blake3: declared_inputs
                    .iter()
                    .find(|i| i.role == "compiler")
                    .unwrap()
                    .digest_blake3
                    .clone(),
                compiler_version_digest_blake3: declared_inputs
                    .iter()
                    .find(|i| i.role == "compiler")
                    .unwrap()
                    .digest_blake3
                    .clone(),
                toolchain_closure_digest_blake3: declared_inputs
                    .iter()
                    .find(|i| i.role == "sysroot")
                    .unwrap()
                    .digest_blake3
                    .clone(),
                execution_platform_digest_blake3: declared_inputs
                    .iter()
                    .find(|i| i.role == "compiler")
                    .unwrap()
                    .digest_blake3
                    .clone(),
                semantic_arguments: Vec::new(),
                admitted_environment: BTreeMap::new(),
                dependency_artifacts: Vec::new(),
                host_artifacts: Vec::new(),
                build_script_facts: Vec::new(),
                native_link_facts: Vec::new(),
                compiler_policy_digest_blake3: bwrap_digest,
            },
            &arguments_blake3,
            &declared_inputs,
            &output_contracts,
        )
        .unwrap();
        let manifest = seal_wrapper_manifest(WrapperInvocationManifestInput {
            policy_id: policy.policy_id.clone(),
            action,
            real_compiler_path: rustc_text.clone(),
            arguments_blake3,
            environment_blake3: environment_identity_blake3(&BTreeMap::new()).unwrap(),
            working_directory: work_dir.display().to_string(),
            readable_roots: policy.readable_roots.clone(),
            writable_roots: policy.writable_roots.clone(),
            declared_inputs,
            output_contracts: output_contracts.clone(),
            effects: policy.effects.clone(),
            limits: policy.limits.clone(),
        })
        .unwrap();
        let manifest_path = work_dir.join("manifest.json");
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let request = seal_wrapper_request(WrapperRequestInput {
            manifest_path: Some(manifest_path.display().to_string()),
            expected_manifest_ref: Some(manifest.manifest_ref.clone()),
            real_compiler_path: rustc_text.clone(),
            arguments,
            admitted_environment: BTreeMap::new(),
            working_directory: work_dir.display().to_string(),
            output_contracts,
        })
        .unwrap();

        // Run 1: Cold cache MISS -> executes real rustc in real bwrap -> emits all 3 outputs.
        let miss = handle_request(&context, &request).unwrap();
        assert_eq!(miss.disposition, WrapperDisposition::Compiled, "stderr={}", String::from_utf8_lossy(&miss.stderr));
        assert_eq!(miss.compiler_status, 0, "stderr={}", String::from_utf8_lossy(&miss.stderr));
        assert!(miss.artifact_commit_complete);

        let d_path = deps_dir.join("cargo_demo-feed01.d");
        let rmeta_path = deps_dir.join("libcargo_demo-feed01.rmeta");
        let rlib_path = deps_dir.join("libcargo_demo-feed01.rlib");
        assert!(d_path.is_file());
        assert!(rmeta_path.is_file());
        assert!(rlib_path.is_file());

        let d_run1 = fs::read_to_string(&d_path).unwrap();
        let rmeta_run1 = fs::read(&rmeta_path).unwrap();
        let rlib_run1 = fs::read(&rlib_path).unwrap();
        assert!(
            d_run1.contains(&format!("{}/libcargo_demo-feed01.rlib:", deps_dir.display())),
            "relocalized .d must reference real_out_dir, got:\n{d_run1}"
        );
        assert!(!d_run1.contains(".stage"), ".d must NEVER embed ephemeral .stage paths:\n{d_run1}");
        assert!(!d_run1.contains(CANONICAL_SANDBOX_STAGE_ROOT), ".d must NEVER leak /mantle-out:\n{d_run1}");

        // Overwrite existing files with sentinel bytes to prove Run 2 atomically replaces existing
        // destinations from cache WITHOUT re-running rustc!
        fs::write(&d_path, b"stale-d").unwrap();
        fs::write(&rmeta_path, b"stale-rmeta").unwrap();
        fs::write(&rlib_path, b"stale-rlib").unwrap();

        // Run 2: Cache HIT over existing destination files!
        let hit = handle_request(&context, &request).unwrap();
        assert_eq!(hit.disposition, WrapperDisposition::LocalHit, "{hit:?}");
        assert_eq!(hit.compiler_status, 0);
        assert!(hit.artifact_commit_complete);
        let hit_receipt_digest = hit.receipt_ref.as_deref().unwrap().rsplit('/').next().unwrap();
        let hit_receipt: WrapperReceipt = serde_json::from_slice(
            &fs::read(options.receipt_dir.join(format!("{hit_receipt_digest}{RECEIPT_SUFFIX}"))).unwrap(),
        )
        .unwrap();
        assert!(!hit_receipt.input.compiler_executed, "cache HIT MUST NOT re-execute rustc");
        assert_eq!(fs::read_to_string(&d_path).unwrap(), d_run1);
        assert_eq!(fs::read(&rmeta_path).unwrap(), rmeta_run1);
        assert_eq!(fs::read(&rlib_path).unwrap(), rlib_run1);

        // === Part B: Manifestless Cargo Wrapper Mode (`synthesize_cargo_contracts: true`) ===
        let synth_args = vec![
            "--crate-name".to_string(),
            "synth_demo".to_string(),
            "--crate-type".to_string(),
            "lib".to_string(),
            "--emit=dep-info,metadata,link".to_string(),
            "-C".to_string(),
            "extra-filename=-c0ffee".to_string(),
            "-L".to_string(),
            deps_dir.display().to_string(),
            "--extern".to_string(),
            format!("dep={}", dep_rlib.display()),
            "--out-dir".to_string(),
            deps_dir.display().to_string(),
            app_src.display().to_string(),
        ];
        let synth_outputs =
            synthesize_cargo_output_contracts(&synth_args, work_dir.to_str().unwrap(), ARTIFACT_LIMIT_BYTES).unwrap();
        let synth_req = seal_wrapper_request(WrapperRequestInput {
            manifest_path: None,
            expected_manifest_ref: None,
            real_compiler_path: rustc_text,
            arguments: synth_args,
            admitted_environment: BTreeMap::new(),
            working_directory: work_dir.display().to_string(),
            output_contracts: synth_outputs,
        })
        .unwrap();
        let synth_miss = handle_request(&context, &synth_req).unwrap();
        assert_eq!(
            synth_miss.disposition,
            WrapperDisposition::Compiled,
            "stderr={}",
            String::from_utf8_lossy(&synth_miss.stderr)
        );
        let synth_d = deps_dir.join("synth_demo-c0ffee.d");
        let synth_rmeta = deps_dir.join("libsynth_demo-c0ffee.rmeta");
        let synth_rlib = deps_dir.join("libsynth_demo-c0ffee.rlib");
        let synth_d_run1 = fs::read_to_string(&synth_d).unwrap();
        let synth_rmeta_run1 = fs::read(&synth_rmeta).unwrap();
        let synth_rlib_run1 = fs::read(&synth_rlib).unwrap();
        assert!(synth_d_run1.contains(&format!("{}/libsynth_demo-c0ffee.rlib:", deps_dir.display())));
        assert!(!synth_d_run1.contains(".stage"));
        assert!(!synth_d_run1.contains(CANONICAL_SANDBOX_STAGE_ROOT));

        // Second manifestless run (over existing destination files!) MUST serve a LocalHit!
        let synth_hit = handle_request(&context, &synth_req).unwrap();
        assert_eq!(synth_hit.disposition, WrapperDisposition::LocalHit, "{synth_hit:?}");
        assert_eq!(fs::read_to_string(&synth_d).unwrap(), synth_d_run1);
        assert_eq!(fs::read(&synth_rmeta).unwrap(), synth_rmeta_run1);
        assert_eq!(fs::read(&synth_rlib).unwrap(), synth_rlib_run1);
    }

    #[test]
    fn top_level_schema_prefix_scanner_handles_preceding_fields_and_rejects_nested_or_late_schema() {
        // 1. > 4 KiB frame with string, object, array, number, and bool fields BEFORE top-level "schema"
        //    succeeds.
        let mut payload = format!(
            "{{\"request_ref\":\"mantle-rustc-request://blake3/{}\",\"nested\":{{\"schema\":\"wrong-nested\",\"k\":\"v\\\"x\"}},\"arr\":[\"a\",{{\"schema\":\"wrong-arr\"}}],\"num\":42,\"flag\":true,\"schema\":\"{WRAPPER_REQUEST_SCHEMA}\",\"pad\":\"",
            "a".repeat(64),
        )
        .into_bytes();
        payload.resize(8_192, b'p');
        payload.extend_from_slice(b"\"}");
        let mut wire = (payload.len() as u64).to_be_bytes().to_vec();
        wire.extend_from_slice(&payload);
        let mut cursor = std::io::Cursor::new(wire);
        let (kind, bytes) = read_dispatched_frame(
            &mut cursor,
            crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            slots::SLOT_FRAME_BYTES,
            cc::MAX_CC_FRAME_BYTES,
        )
        .expect("> 4 KiB frame with preceding string/object/array fields before top-level schema must succeed");
        assert_eq!(kind, DispatchedSchema::Wrapper);
        assert_eq!(bytes.len(), payload.len());

        // 2. > 4 KiB frame with ONLY a nested `{"nested":{"schema":"..."}}` MUST fail closed.
        let mut nested_only =
            format!("{{\"nested\":{{\"schema\":\"{WRAPPER_REQUEST_SCHEMA}\"}},\"pad\":\"",).into_bytes();
        nested_only.resize(8_192, b'q');
        nested_only.extend_from_slice(b"\"}");
        let mut nested_wire = (nested_only.len() as u64).to_be_bytes().to_vec();
        nested_wire.extend_from_slice(&nested_only);
        let mut nested_cursor = std::io::Cursor::new(nested_wire);
        let nested_err = read_dispatched_frame(
            &mut nested_cursor,
            crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            slots::SLOT_FRAME_BYTES,
            cc::MAX_CC_FRAME_BYTES,
        )
        .unwrap_err();
        assert!(
            matches!(nested_err, Error::Bound(ref code) if code == "rustc-wrapper-frame-schema-prefix-invalid"),
            "{nested_err:?}"
        );
    }

    #[test]
    fn synthesized_cargo_mode_rejects_dotdot_traversal_in_source_extern_and_search_path() {
        const ARTIFACT_LIMIT_BYTES: u64 = 64 * 1024 * 1024;
        const EXECUTABLE_LIMIT_BYTES: u64 = crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES;
        let root = tempfile::tempdir().unwrap();
        let allowed_dir = root.path().join("allowed");
        let work_dir = allowed_dir.join("work");
        let out_dir = work_dir.join("deps");
        let secret_dir = root.path().join("secret");
        fs::create_dir_all(&out_dir).unwrap();
        fs::create_dir_all(&secret_dir).unwrap();
        fs::write(secret_dir.join("foo.rs"), "pub fn secret() {}\n").unwrap();
        fs::write(secret_dir.join("libsecret.rlib"), b"secret").unwrap();
        let valid_src = work_dir.join("lib.rs");
        fs::write(&valid_src, "pub fn ok() {}\n").unwrap();

        let bwrap_path = find_test_executable(BWRAP_BASENAME);
        let bwrap_digest = hash_file_bounded(&bwrap_path, ARTIFACT_LIMIT_BYTES).unwrap();
        let rustc_path = fs::canonicalize(find_test_executable("rustc")).unwrap();
        let rustc_text = rustc_path.to_str().unwrap().to_string();
        let _rustc_digest = hash_file_bounded(&rustc_path, EXECUTABLE_LIMIT_BYTES).unwrap();

        let allowed_text = allowed_dir.to_str().unwrap().to_string();
        let mut readable_roots = vec!["/nix/store".to_string(), allowed_text.clone()];
        readable_roots.sort();
        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "synth-traversal-reject-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::LocalReadWrite,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots,
            writable_roots: vec![allowed_text],
            allowed_environment: Vec::new(),
            effects: crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            },
            limits: crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: 10_000,
                stdout_bytes: 65_536,
                stderr_bytes: 65_536,
                artifact_bytes: ARTIFACT_LIMIT_BYTES,
            },
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: bwrap_path.display().to_string(),
            sandbox_program_blake3: bwrap_digest,
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: true,
            local_writes_enabled: true,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: false,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: true,
            synthesize_cargo_contracts: true,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();

        let options = DaemonOptions {
            policy_path: write_policy_fixture(root.path(), &policy),
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };
        let context = open_daemon_context(&options).unwrap();
        let work_text = work_dir.to_str().unwrap().to_string();
        let out_text = out_dir.to_str().unwrap().to_string();

        let traversal_cases = [
            // 1. `..` traversal in source_file
            vec![
                "--crate-name".to_string(),
                "trav_src".to_string(),
                "--crate-type".to_string(),
                "lib".to_string(),
                "--out-dir".to_string(),
                out_text.clone(),
                "../../secret/foo.rs".to_string(),
            ],
            // 2. `..` traversal in `--extern`
            vec![
                "--crate-name".to_string(),
                "trav_ext".to_string(),
                "--crate-type".to_string(),
                "lib".to_string(),
                "--out-dir".to_string(),
                out_text.clone(),
                "--extern".to_string(),
                format!("secret={work_text}/../../secret/libsecret.rlib"),
                valid_src.display().to_string(),
            ],
            // 3. `..` traversal in `-L`
            vec![
                "--crate-name".to_string(),
                "trav_search".to_string(),
                "--crate-type".to_string(),
                "lib".to_string(),
                "--out-dir".to_string(),
                out_text,
                "-L".to_string(),
                format!("{work_text}/../../secret"),
                valid_src.display().to_string(),
            ],
        ];
        for args in traversal_cases {
            let outputs = synthesize_cargo_output_contracts(&args, &work_text, ARTIFACT_LIMIT_BYTES).unwrap();
            let req = seal_wrapper_request(WrapperRequestInput {
                manifest_path: None,
                expected_manifest_ref: None,
                real_compiler_path: rustc_text.clone(),
                arguments: args.clone(),
                admitted_environment: BTreeMap::new(),
                working_directory: work_text.clone(),
                output_contracts: outputs,
            })
            .unwrap();
            let resp = handle_request(&context, &req).unwrap();
            assert_eq!(resp.disposition, WrapperDisposition::Rejected, "args={args:?}, resp={resp:?}");
            assert_eq!(resp.bypass_class, Some(WrapperBypassClass::InputOutOfRoot), "args={args:?}, resp={resp:?}");
            assert!(!resp.artifact_commit_complete);
        }
    }

    #[test]
    fn build_client_request_with_legacy_policy_json_synthesizes_real_cargo_multi_output_contracts_and_rejects_malformed_invocations()
     {
        let root = Builder::new().prefix("mantle-cargo-client-req-").tempdir().unwrap();
        let out_dir = root.path().join("target/debug/deps");
        let build_out_dir = root.path().join("target/debug/build/demo-1234");
        fs::create_dir_all(&out_dir).unwrap();
        fs::create_dir_all(&build_out_dir).unwrap();
        let lib_src = root.path().join("lib.rs");
        let pm_src = root.path().join("pm.rs");
        let bs_src = root.path().join("build.rs");
        fs::write(&lib_src, "pub fn answer() -> u32 { 42 }\n").unwrap();
        fs::write(&pm_src, "").unwrap();
        fs::write(&bs_src, "fn main() {}\n").unwrap();

        let rustc_path = find_test_executable("rustc");
        let bwrap_path = root.path().join("fake-bwrap");
        fs::write(&bwrap_path, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bwrap_path, fs::Permissions::from_mode(0o700)).unwrap();
        let bwrap_b3 = hash_file_bounded(&bwrap_path, MAX_POLICY_BYTES).unwrap();

        // Production-shaped legacy policy JSON omitting both `synthesize_cargo_contracts` and
        // `replace_existing_outputs` (matching `/etc/kiln/mantle-rust-cache-policy.json`).
        let legacy_policy_json = serde_json::json!({
            "schema": crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA,
            "policy_id": "legacy-cargo-default-v1",
            "cache_mode": "local-read-write",
            "failure_mode": "fail-closed",
            "socket_path": root.path().join("daemon.sock").display().to_string(),
            "allowed_peer_uids": [unsafe { libc::geteuid() }],
            "readable_roots": [root.path().display().to_string()],
            "writable_roots": [root.path().display().to_string()],
            "allowed_environment": ["PATH"],
            "effects": {
                "filesystem": "declared-roots",
                "network": "deny",
                "clock": "allow",
                "randomness": "allow"
            },
            "limits": {
                "elapsed_millis": 30000,
                "stdout_bytes": 65536,
                "stderr_bytes": 65536,
                "artifact_bytes": 16777216
            },
            "max_request_bytes": 1048576,
            "max_response_bytes": 1048576,
            "max_concurrency": 1,
            "sandbox_program": bwrap_path.display().to_string(),
            "sandbox_program_blake3": bwrap_b3,
            "result_sources": [],
            "shared_trust_policy": null,
            "publication": {
                "enabled": false,
                "source_id": null,
                "signer_name": null,
                "signing_key_path": null
            },
            "local_reads_enabled": true,
            "local_writes_enabled": true,
            "shared_reads_enabled": false,
            "shared_writes_enabled": false,
            "redact_environment_values": true
        });
        let policy: WrapperDaemonPolicy = serde_json::from_value(legacy_policy_json).unwrap();
        validate_wrapper_policy(&policy).unwrap();
        assert!(policy.synthesize_cargo_contracts, "legacy policy JSON MUST default synthesize_cargo_contracts=true");

        let compiler_os = rustc_path.into_os_string();
        let out_str = out_dir.display().to_string();
        let build_out_str = build_out_dir.display().to_string();

        // 1. Real Cargo library (`--emit=dep-info,metadata,link` + `extra-filename`).
        let lib_req = build_client_request(&policy, &compiler_os, vec![
            "--crate-name".to_string(),
            "vein_core".to_string(),
            "--edition=2024".to_string(),
            lib_src.display().to_string(),
            "--crate-type".to_string(),
            "lib".to_string(),
            "--emit=dep-info,metadata,link".to_string(),
            "-C".to_string(),
            "extra-filename=-abc123".to_string(),
            "--out-dir".to_string(),
            out_str.clone(),
        ])
        .expect("Cargo lib --emit=dep-info,metadata,link must NOT trip rustc-wrapper-output-count-invalid");
        let lib_rels: Vec<(&str, bool)> = lib_req
            .input
            .output_contracts
            .iter()
            .map(|c| (c.staged_relative_path.as_str(), c.executable))
            .collect();
        assert_eq!(lib_rels, vec![
            ("libvein_core-abc123.rlib", false),
            ("libvein_core-abc123.rmeta", false),
            ("vein_core-abc123.d", false),
        ]);

        // 2. Real Cargo `--emit=dep-info,link` test harness (`--test`).
        let test_req = build_client_request(&policy, &compiler_os, vec![
            "--crate-name".to_string(),
            "vein_core".to_string(),
            lib_src.display().to_string(),
            "--emit=dep-info,link".to_string(),
            "--test".to_string(),
            "-C".to_string(),
            "extra-filename=-dead01".to_string(),
            "--out-dir".to_string(),
            out_str.clone(),
        ])
        .expect("Cargo --test --emit=dep-info,link must NOT trip rustc-wrapper-output-count-invalid");
        let test_rels: Vec<(&str, bool)> = test_req
            .input
            .output_contracts
            .iter()
            .map(|c| (c.staged_relative_path.as_str(), c.executable))
            .collect();
        assert_eq!(test_rels, vec![("vein_core-dead01", true), ("vein_core-dead01.d", false)]);

        // 3. Real Cargo proc-macro `.so` (`--crate-type proc-macro --emit=dep-info,link`).
        let pm_req = build_client_request(&policy, &compiler_os, vec![
            "--crate-name".to_string(),
            "vein_macros".to_string(),
            pm_src.display().to_string(),
            "--crate-type".to_string(),
            "proc-macro".to_string(),
            "--emit=dep-info,link".to_string(),
            "-C".to_string(),
            "prefer-dynamic".to_string(),
            "-C".to_string(),
            "extra-filename=-pm01".to_string(),
            "--out-dir".to_string(),
            out_str.clone(),
            "--extern".to_string(),
            "proc_macro".to_string(),
        ])
        .expect("Cargo proc-macro must NOT trip rustc-wrapper-output-count-invalid");
        let pm_rels: Vec<(&str, bool)> = pm_req
            .input
            .output_contracts
            .iter()
            .map(|c| (c.staged_relative_path.as_str(), c.executable))
            .collect();
        assert_eq!(pm_rels, vec![("libvein_macros-pm01.so", true), ("vein_macros-pm01.d", false),]);

        // 4. Real Cargo build script (`build_script_build`, `--emit=dep-info,link`).
        let bs_req = build_client_request(&policy, &compiler_os, vec![
            "--crate-name".to_string(),
            "build_script_build".to_string(),
            bs_src.display().to_string(),
            "--crate-type".to_string(),
            "bin".to_string(),
            "--emit=dep-info,link".to_string(),
            "-C".to_string(),
            "extra-filename=-bs01".to_string(),
            "--out-dir".to_string(),
            build_out_str,
        ])
        .expect("Cargo build script must NOT trip rustc-wrapper-output-count-invalid");
        let bs_rels: Vec<(&str, bool)> = bs_req
            .input
            .output_contracts
            .iter()
            .map(|c| (c.staged_relative_path.as_str(), c.executable))
            .collect();
        assert_eq!(bs_rels, vec![("build_script_build-bs01", true), ("build_script_build-bs01.d", false),]);

        // 5. Negative fail-closed tests: malformed invocations MUST still be rejected.
        let malformed_cases: [(&str, Vec<String>); 6] = [
            ("rustc-argv-source-missing", vec![
                "--crate-name".to_string(),
                "nosrc".to_string(),
                "--out-dir".to_string(),
                out_str.clone(),
            ]),
            ("rustc-argv-source-missing", vec![
                "--crate-name".to_string(),
                "stdin_src".to_string(),
                "--out-dir".to_string(),
                out_str.clone(),
                "-".to_string(),
            ]),
            ("rustc-argv-emit-kind-unsupported", vec![
                "--crate-name".to_string(),
                "bad_emit".to_string(),
                "--emit=bogus".to_string(),
                "--out-dir".to_string(),
                out_str.clone(),
                lib_src.display().to_string(),
            ]),
            ("rustc-argv-crate-type-unsupported", vec![
                "--crate-name".to_string(),
                "bad_ct".to_string(),
                "--crate-type=unknown".to_string(),
                "--out-dir".to_string(),
                out_str.clone(),
                lib_src.display().to_string(),
            ]),
            ("rustc-argv-path-traversal-rejected", vec![
                "--crate-name".to_string(),
                "trav".to_string(),
                "--out-dir".to_string(),
                format!("{out_str}/../../escape"),
                lib_src.display().to_string(),
            ]),
            ("rustc-argv-output-file-multiple-crate-types-unsupported", vec![
                "--crate-name".to_string(),
                "multi_o".to_string(),
                "--crate-type=bin,lib".to_string(),
                "-o".to_string(),
                format!("{out_str}/multi"),
                lib_src.display().to_string(),
            ]),
        ];
        for (expected_code, bad_args) in malformed_cases {
            let err = build_client_request(&policy, &compiler_os, bad_args.clone())
                .expect_err("malformed invocation must fail closed");
            assert_eq!(err.to_string(), expected_code, "args={bad_args:?}");
            let bad_os: Vec<OsString> = bad_args.iter().map(OsString::from).collect();
            let status = run_wrapper_with_loaded_policy(&policy, &compiler_os, &bad_os).unwrap();
            assert_eq!(status, EXIT_PROTOCOL_FAILURE, "FailClosed must exit 70 for args={bad_args:?}");
        }
    }

    #[test]
    fn legacy_policy_json_caches_and_restores_real_cargo_lib_proc_macro_and_build_script_in_bwrap() {
        const ARTIFACT_LIMIT_BYTES: u64 = 64 * 1024 * 1024;
        let root = tempfile::tempdir().unwrap();
        let work_dir = root.path().join("workspace");
        let deps_dir = work_dir.join("target/debug/deps");
        let build_dir = work_dir.join("target/debug/build/demo-bs01");
        fs::create_dir_all(&deps_dir).unwrap();
        fs::create_dir_all(&build_dir).unwrap();

        let lib_src = work_dir.join("lib.rs");
        let pm_src = work_dir.join("pm.rs");
        let bs_src = work_dir.join("build.rs");
        fs::write(&lib_src, "pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();
        fs::write(&pm_src, "").unwrap();
        fs::write(&bs_src, "fn main() { println!(\"cargo:rustc-cfg=mantle_cached\"); }\n").unwrap();

        let bwrap_path = find_test_executable(BWRAP_BASENAME);
        let bwrap_digest = hash_file_bounded(&bwrap_path, ARTIFACT_LIMIT_BYTES).unwrap();
        let rustc_path = fs::canonicalize(find_test_executable("rustc")).unwrap();
        let cc_path = fs::canonicalize(find_test_executable("cc")).unwrap();
        let compiler_os = rustc_path.clone().into_os_string();

        let root_text = root.path().to_str().unwrap().to_string();
        let cwd_text = std::env::current_dir().unwrap().to_str().unwrap().to_string();
        let mut readable_roots = vec!["/nix/store".to_string(), root_text.clone(), cwd_text];
        readable_roots.sort();
        readable_roots.dedup();

        // Write a legacy policy JSON file omitting `synthesize_cargo_contracts` and
        // `replace_existing_outputs`, matching `/etc/kiln/mantle-rust-cache-policy.json`.
        let legacy_json = serde_json::json!({
            "schema": crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA,
            "policy_id": "legacy-bwrap-cargo-e2e-v1",
            "cache_mode": "local-read-write",
            "failure_mode": "fail-closed",
            "socket_path": root.path().join("daemon.sock").display().to_string(),
            "allowed_peer_uids": [unsafe { libc::geteuid() }],
            "readable_roots": readable_roots,
            "writable_roots": [root_text],
            "allowed_environment": [],
            "effects": {
                "filesystem": "declared-roots",
                "network": "deny",
                "clock": "allow",
                "randomness": "allow"
            },
            "limits": {
                "elapsed_millis": 30000,
                "stdout_bytes": 65536,
                "stderr_bytes": 65536,
                "artifact_bytes": ARTIFACT_LIMIT_BYTES
            },
            "max_request_bytes": crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            "max_response_bytes": crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            "max_concurrency": 1,
            "sandbox_program": bwrap_path.display().to_string(),
            "sandbox_program_blake3": bwrap_digest,
            "result_sources": [],
            "shared_trust_policy": null,
            "publication": {
                "enabled": false,
                "source_id": null,
                "signer_name": null,
                "signing_key_path": null
            },
            "local_reads_enabled": true,
            "local_writes_enabled": true,
            "shared_reads_enabled": false,
            "shared_writes_enabled": false,
            "redact_environment_values": true
        });
        let policy_path = root.path().join("legacy-policy.json");
        fs::write(&policy_path, serde_json::to_vec_pretty(&legacy_json).unwrap()).unwrap();
        let policy: WrapperDaemonPolicy = serde_json::from_value(legacy_json).unwrap();
        assert!(policy.synthesize_cargo_contracts);
        assert!(!policy.replace_existing_outputs);

        let options = DaemonOptions {
            policy_path,
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };
        let context = open_daemon_context(&options).unwrap();

        // 1. Library crate: `--emit=dep-info,metadata,link` -> miss -> overwrite -> LocalHit!
        let lib_req = build_client_request(&policy, &compiler_os, vec![
            "--crate-name".to_string(),
            "legacy_lib".to_string(),
            "--crate-type".to_string(),
            "lib".to_string(),
            "--emit=dep-info,metadata,link".to_string(),
            "-C".to_string(),
            "extra-filename=-11aa".to_string(),
            "--out-dir".to_string(),
            deps_dir.display().to_string(),
            lib_src.display().to_string(),
        ])
        .unwrap();
        let lib_miss = handle_request(&context, &lib_req).unwrap();
        assert_eq!(
            lib_miss.disposition,
            WrapperDisposition::Compiled,
            "stderr={}",
            String::from_utf8_lossy(&lib_miss.stderr)
        );
        assert_eq!(lib_miss.compiler_status, 0, "stderr={}", String::from_utf8_lossy(&lib_miss.stderr));
        let lib_rlib = deps_dir.join("liblegacy_lib-11aa.rlib");
        let lib_rmeta = deps_dir.join("liblegacy_lib-11aa.rmeta");
        let lib_d = deps_dir.join("legacy_lib-11aa.d");
        let orig_rlib = fs::read(&lib_rlib).unwrap();
        let orig_rmeta = fs::read(&lib_rmeta).unwrap();
        let orig_d = fs::read_to_string(&lib_d).unwrap();
        fs::write(&lib_rlib, b"stale").unwrap();
        fs::write(&lib_rmeta, b"stale").unwrap();
        fs::write(&lib_d, b"stale").unwrap();
        let lib_hit = handle_request(&context, &lib_req).unwrap();
        assert_eq!(lib_hit.disposition, WrapperDisposition::LocalHit, "{lib_hit:?}");
        assert_eq!(fs::read(&lib_rlib).unwrap(), orig_rlib);
        assert_eq!(fs::read(&lib_rmeta).unwrap(), orig_rmeta);
        assert_eq!(fs::read_to_string(&lib_d).unwrap(), orig_d);

        // 2. Proc-macro crate: `--crate-type proc-macro --emit=dep-info,link` -> miss -> LocalHit!
        let pm_req = build_client_request(&policy, &compiler_os, vec![
            "--crate-name".to_string(),
            "legacy_pm".to_string(),
            "--crate-type".to_string(),
            "proc-macro".to_string(),
            "--emit=dep-info,link".to_string(),
            "-C".to_string(),
            format!("linker={}", cc_path.display()),
            "-C".to_string(),
            "extra-filename=-22bb".to_string(),
            "--out-dir".to_string(),
            deps_dir.display().to_string(),
            pm_src.display().to_string(),
        ])
        .unwrap();
        let pm_miss = handle_request(&context, &pm_req).unwrap();
        assert_eq!(
            pm_miss.disposition,
            WrapperDisposition::Compiled,
            "stderr={}",
            String::from_utf8_lossy(&pm_miss.stderr)
        );
        assert_eq!(pm_miss.compiler_status, 0, "stderr={}", String::from_utf8_lossy(&pm_miss.stderr));
        let pm_so = deps_dir.join("liblegacy_pm-22bb.so");
        let pm_d = deps_dir.join("legacy_pm-22bb.d");
        let orig_pm_so = fs::read(&pm_so).unwrap();
        assert!(fs::metadata(&pm_so).unwrap().permissions().mode() & 0o111 != 0);
        fs::remove_file(&pm_so).unwrap();
        fs::remove_file(&pm_d).unwrap();
        let pm_hit = handle_request(&context, &pm_req).unwrap();
        assert_eq!(pm_hit.disposition, WrapperDisposition::LocalHit, "{pm_hit:?}");
        assert_eq!(fs::read(&pm_so).unwrap(), orig_pm_so);
        assert!(fs::metadata(&pm_so).unwrap().permissions().mode() & 0o111 != 0);
        assert!(pm_d.is_file());

        // 3. Build script: `--crate-name build_script_build --crate-type bin --emit=dep-info,link` -> miss
        //    -> LocalHit!
        let bs_req = build_client_request(&policy, &compiler_os, vec![
            "--crate-name".to_string(),
            "build_script_build".to_string(),
            "--crate-type".to_string(),
            "bin".to_string(),
            "--emit=dep-info,link".to_string(),
            "-C".to_string(),
            format!("linker={}", cc_path.display()),
            "-C".to_string(),
            "extra-filename=-33cc".to_string(),
            "--out-dir".to_string(),
            build_dir.display().to_string(),
            bs_src.display().to_string(),
        ])
        .unwrap();
        let bs_miss = handle_request(&context, &bs_req).unwrap();
        assert_eq!(
            bs_miss.disposition,
            WrapperDisposition::Compiled,
            "stderr={}",
            String::from_utf8_lossy(&bs_miss.stderr)
        );
        assert_eq!(bs_miss.compiler_status, 0, "stderr={}", String::from_utf8_lossy(&bs_miss.stderr));
        let bs_bin = build_dir.join("build_script_build-33cc");
        let bs_d = build_dir.join("build_script_build-33cc.d");
        fs::remove_file(&bs_bin).unwrap();
        fs::remove_file(&bs_d).unwrap();
        let bs_hit = handle_request(&context, &bs_req).unwrap();
        assert_eq!(bs_hit.disposition, WrapperDisposition::LocalHit, "{bs_hit:?}");
        let exec_out = Command::new(&bs_bin).output().expect("execute restored build script binary");
        assert!(exec_out.status.success());
        assert_eq!(String::from_utf8_lossy(&exec_out.stdout).trim(), "cargo:rustc-cfg=mantle_cached");
    }

    #[test]
    fn async_shared_publish_flag_and_slot_fairness_parsers() {
        assert!(parse_async_shared_publish_flag(Some("1")));
        assert!(parse_async_shared_publish_flag(Some("true")));
        assert!(parse_async_shared_publish_flag(Some("YES")));
        assert!(!parse_async_shared_publish_flag(Some("0")));
        assert!(!parse_async_shared_publish_flag(Some("false")));
        assert!(!parse_async_shared_publish_flag(None));

        assert_eq!(parse_slot_fairness("fewest-held").unwrap(), SlotFairness::FewestHeldFirst);
        assert_eq!(parse_slot_fairness("fewest_held_first").unwrap(), SlotFairness::FewestHeldFirst);
        assert_eq!(parse_slot_fairness("round-robin").unwrap(), SlotFairness::RoundRobin);
        assert_eq!(parse_slot_fairness("round_robin").unwrap(), SlotFairness::RoundRobin);
        assert!(parse_slot_fairness("fifo").is_err());

        let default_slots = default_slot_policy(8);
        assert_eq!(default_slots.fairness, SlotFairness::FewestHeldFirst);
        assert_eq!(default_slots.total_slots, 8);
        assert!(default_slots.validate().is_ok());
    }

    #[test]
    fn open_slot_authority_applies_fewest_held_fairness_override() {
        let root = Builder::new().prefix("slot-fairness-override-").tempdir().unwrap();
        let policy_path = root.path().join("daemon-policy.json");
        let slot_policy_path = root.path().join("compile-slot-policy.json");
        let slot_policy = SlotPolicy {
            schema: SLOT_POLICY_SCHEMA.to_string(),
            total_slots: 4,
            per_build_max: 4,
            total_queue: 16,
            per_build_queue: 8,
            wait_timeout_ms: 5_000,
            fairness: SlotFairness::RoundRobin,
        };
        fs::write(&slot_policy_path, serde_json::to_vec_pretty(&slot_policy).unwrap()).unwrap();

        let options = DaemonOptions {
            policy_path,
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };

        let authority = open_slot_authority(&options, Some(SlotFairness::FewestHeldFirst))
            .unwrap()
            .expect("slot authority must open");
        let socket_path = root.path().join("slot-override.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let server_authority = Arc::clone(&authority);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let req: slots::SlotAcquireRequest = read_frame(&mut stream, slots::SLOT_FRAME_BYTES).unwrap();
            server_authority.handle_connection(&mut stream, req).unwrap();
        });
        let outcome = slots::acquire_slot(&socket_path, "probe-build", Duration::from_secs(5));
        let lease = match outcome {
            slots::SlotClientOutcome::Granted(lease) => lease,
            slots::SlotClientOutcome::Degraded(degraded) => panic!("unexpected degraded slot: {degraded:?}"),
        };
        assert_eq!(lease.grant_receipt.fairness, SlotFairness::FewestHeldFirst);
        lease.release().unwrap();
        server.join().unwrap();
    }

    struct GateRustResultSource {
        inner: Arc<DirectoryRustResultSource>,
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        entered: Arc<AtomicBool>,
        fail_publish: bool,
    }

    #[async_trait::async_trait]
    impl RustResultSource for GateRustResultSource {
        fn source_id(&self) -> &str {
            self.inner.source_id()
        }

        fn is_remote(&self) -> bool {
            self.inner.is_remote()
        }

        async fn lookup(
            &self,
            action_ref: &str,
            max_candidates: u32,
            max_metadata_bytes: u64,
        ) -> Result<crunch_rust_cache::shared::SharedSourceLookup, crunch_rust_cache::shared::SourceError> {
            self.inner.lookup(action_ref, max_candidates, max_metadata_bytes).await
        }

        async fn fetch_envelope(
            &self,
            envelope_ref: &str,
            max_metadata_bytes: u64,
        ) -> Result<Vec<u8>, crunch_rust_cache::shared::SourceError> {
            self.inner.fetch_envelope(envelope_ref, max_metadata_bytes).await
        }

        async fn fetch_object(
            &self,
            object_ref: &str,
            destination: &Path,
            max_transfer_bytes: u64,
        ) -> Result<u64, crunch_rust_cache::shared::SourceError> {
            self.inner.fetch_object(object_ref, destination, max_transfer_bytes).await
        }

        async fn publish_object(
            &self,
            object_ref: &str,
            source: &Path,
            size_bytes: u64,
        ) -> Result<(), crunch_rust_cache::shared::SourceError> {
            if self.fail_publish {
                return Err(crunch_rust_cache::shared::SourceError::new("injected-shared-failure"));
            }
            self.entered.store(true, Ordering::SeqCst);
            {
                let (lock, cv) = &*self.gate;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cv.wait(released).unwrap();
                }
            }
            self.inner.publish_object(object_ref, source, size_bytes).await
        }

        async fn publish_envelope(
            &self,
            envelope_ref: &str,
            bytes: &[u8],
        ) -> Result<(), crunch_rust_cache::shared::SourceError> {
            if self.fail_publish {
                return Err(crunch_rust_cache::shared::SourceError::new("injected-shared-failure"));
            }
            self.inner.publish_envelope(envelope_ref, bytes).await
        }

        async fn publish_candidate(
            &self,
            candidate: &crunch_rust_cache::shared::SharedRustCandidateClaim,
        ) -> Result<(), crunch_rust_cache::shared::SourceError> {
            if self.fail_publish {
                return Err(crunch_rust_cache::shared::SourceError::new("injected-shared-failure"));
            }
            self.inner.publish_candidate(candidate).await
        }
    }

    #[test]
    fn publish_verified_compile_async_shared_queue_nonblocking_and_sync_strict_failure() {
        let root = Builder::new().prefix("async-shared-publish-").tempdir().unwrap();
        let input_path = root.path().join("input.bin");
        let output_async = root.path().join("output-async.bin");
        let output_sync = root.path().join("output-sync.bin");
        let sandbox_path = root.path().join("sandbox-adapter");
        fs::write(&input_path, b"async-shared-mirror-payload").unwrap();
        fs::write(&sandbox_path, b"#!/bin/sh\ntest \"$1\" = \"--\" || exit 64\nshift\nexec \"$@\"\n").unwrap();
        fs::set_permissions(&sandbox_path, fs::Permissions::from_mode(0o700)).unwrap();

        let compiler_path = root.path().join("cp");
        fs::copy(find_test_executable("cp"), &compiler_path).unwrap();
        fs::set_permissions(&compiler_path, fs::Permissions::from_mode(0o700)).unwrap();

        let compiler_digest =
            hash_file_bounded(&compiler_path, crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES).unwrap();
        let source_digest = hash_file_bounded(&input_path, 1_048_576).unwrap();
        let sandbox_digest = hash_file_bounded(&sandbox_path, 1_048_576).unwrap();

        let shared_dir = root.path().join("shared-cas");
        let real_shared = Arc::new(DirectoryRustResultSource::open(shared_dir.clone(), false).unwrap());
        let signing_key_bytes = [0x42_u8; SIGNING_KEY_BYTES];
        let signing_key = SigningKey::from_bytes(&signing_key_bytes);
        let signing_key_path = root.path().join("signing.key");
        fs::write(&signing_key_path, signing_key_bytes).unwrap();

        let make_policy_and_request = |label: &str, out_path: &Path| {
            let root_text = root.path().to_str().unwrap().to_string();
            let compiler_text = compiler_path.display().to_string();
            let input_text = input_path.display().to_string();
            let output_text = out_path.display().to_string();
            let policy_id = format!("async-test-policy-{label}");
            let base_action =
                crunch_rust_cache_core::canonical_rust_action(crunch_rust_cache_core::RustUnitActionInput {
                    unit_id: format!("unit-{label}"),
                    package_id: "pkg-0.1.0".to_string(),
                    crate_name: "demo_async".to_string(),
                    target_kind: "lib".to_string(),
                    execution_kind: "target".to_string(),
                    host_triple: "x86_64-unknown-linux-gnu".to_string(),
                    target_triple: "x86_64-unknown-linux-gnu".to_string(),
                    profile: "test".to_string(),
                    mode: "build".to_string(),
                    features: Vec::new(),
                    source_digest_blake3: source_digest.clone(),
                    compiler_digest_blake3: compiler_digest.clone(),
                    compiler_version_digest_blake3: compiler_digest.clone(),
                    toolchain_closure_digest_blake3: compiler_digest.clone(),
                    execution_platform_digest_blake3: compiler_digest.clone(),
                    semantic_arguments: vec![crunch_rust_cache_core::RustSemanticArgument {
                        value: format!("copy-{label}"),
                        contains_absolute_path: false,
                        absolute_paths_classified: false,
                    }],
                    admitted_environment: BTreeMap::new(),
                    dependency_artifacts: Vec::new(),
                    host_artifacts: Vec::new(),
                    build_script_facts: Vec::new(),
                    native_link_facts: Vec::new(),
                    compiler_policy_digest_blake3: sandbox_digest.clone(),
                })
                .unwrap();
            let limits = crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: 5_000,
                stdout_bytes: 65_536,
                stderr_bytes: 65_536,
                artifact_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_ARTIFACT_BYTES,
            };
            let effects = crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            };
            let policy = WrapperDaemonPolicy {
                schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
                policy_id: policy_id.clone(),
                cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::SharedReadWrite,
                failure_mode: WrapperFailureMode::FailClosed,
                socket_path: root.path().join(format!("daemon-{label}.sock")).display().to_string(),
                allowed_peer_uids: vec![unsafe { libc::geteuid() }],
                readable_roots: vec![root_text.clone()],
                writable_roots: vec![root_text.clone()],
                allowed_environment: Vec::new(),
                effects: effects.clone(),
                limits: limits.clone(),
                max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
                max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
                max_concurrency: 1,
                sandbox_program: sandbox_path.display().to_string(),
                sandbox_program_blake3: sandbox_digest.clone(),
                result_sources: vec![crunch_rust_cache_core::wrapper::WrapperResultSourcePolicy {
                    priority: 0,
                    source_id: real_shared.source_id().to_string(),
                    kind: crunch_rust_cache_core::wrapper::WrapperResultSourceKind::Directory,
                    endpoint: shared_dir.display().to_string(),
                }],
                shared_trust_policy: Some(crunch_rust_cache_core::shared::RustResultTrustPolicy {
                    schema: crunch_rust_cache_core::shared::SHARED_RUST_TRUST_POLICY_SCHEMA.to_string(),
                    policy_id: format!("async-test-trust-{label}"),
                    accepted_producer_policy_ids: vec![policy_id.clone()],
                    trusted_keys: vec![crunch_rust_cache_core::shared::TrustedRustResultKey {
                        signer_name: "async-test-signer".to_string(),
                        verifier_key_hex: data_encoding::HEXLOWER.encode(signing_key.verifying_key().as_bytes()),
                    }],
                }),
                publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                    enabled: true,
                    source_id: Some(real_shared.source_id().to_string()),
                    signer_name: Some("async-test-signer".to_string()),
                    signing_key_path: Some(signing_key_path.display().to_string()),
                },
                local_reads_enabled: true,
                local_writes_enabled: true,
                shared_reads_enabled: true,
                shared_writes_enabled: true,
                redact_environment_values: true,
                canonical_remap_enabled: false,
                entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
                canonicalize_ar_outputs: false,
                canonicalize_archive_outputs: false,
                canonicalize_elf_outputs: false,
                replace_existing_outputs: false,
                synthesize_cargo_contracts: false,
                allow_cc_client_publish_multi_uid: false,
            };
            validate_wrapper_policy(&policy).unwrap();
            let policy_path = root.path().join(format!("policy-{label}.json"));
            fs::write(&policy_path, serde_json::to_vec_pretty(&policy).unwrap()).unwrap();

            let arguments = vec![input_text.clone(), output_text.clone()];
            let output_contracts = vec![WrapperOutputContract {
                kind: WrapperArtifactKind::File,
                destination_path: output_text,
                staged_relative_path: out_path.file_name().unwrap().to_str().unwrap().to_string(),
                max_bytes: 1_048_576,
                executable: false,
            }];
            let declared_inputs = vec![
                DeclaredInput {
                    role: "compiler".to_string(),
                    path: compiler_text.clone(),
                    kind: DeclaredInputKind::File,
                    digest_blake3: compiler_digest.clone(),
                },
                DeclaredInput {
                    role: "source".to_string(),
                    path: input_text,
                    kind: DeclaredInputKind::File,
                    digest_blake3: source_digest.clone(),
                },
                DeclaredInput {
                    role: "sysroot".to_string(),
                    path: compiler_text.clone(),
                    kind: DeclaredInputKind::File,
                    digest_blake3: compiler_digest.clone(),
                },
            ];
            let arguments_blake3 = arguments_identity_blake3(&arguments).unwrap();
            let action =
                canonical_wrapper_action(base_action.input, &arguments_blake3, &declared_inputs, &output_contracts)
                    .unwrap();
            let manifest_path = root.path().join(format!("manifest-{label}.json"));
            let manifest = seal_wrapper_manifest(WrapperInvocationManifestInput {
                policy_id: policy.policy_id.clone(),
                action: action.clone(),
                real_compiler_path: compiler_text.clone(),
                arguments_blake3,
                environment_blake3: environment_identity_blake3(&BTreeMap::new()).unwrap(),
                working_directory: root_text.clone(),
                readable_roots: policy.readable_roots.clone(),
                writable_roots: policy.writable_roots.clone(),
                declared_inputs,
                output_contracts: output_contracts.clone(),
                effects,
                limits,
            })
            .unwrap();
            fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();

            let request = seal_wrapper_request(WrapperRequestInput {
                manifest_path: Some(manifest_path.display().to_string()),
                expected_manifest_ref: Some(manifest.manifest_ref.clone()),
                real_compiler_path: compiler_text,
                arguments,
                admitted_environment: BTreeMap::new(),
                working_directory: root_text,
                output_contracts,
            })
            .unwrap();

            (policy_path, request, action.action_ref)
        };

        // Case 1: `async_shared_publication == true` -> commits local output IMMEDIATELY while
        // shared mirror is blocked on a gate, then mirrors cleanly in the background once released.
        let (policy_async_path, req_async, action_ref_async) = make_policy_and_request("async", &output_async);
        let options_async = DaemonOptions {
            policy_path: policy_async_path,
            state_dir: root.path().join("state-async"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store-async"),
            receipt_dir: root.path().join("receipts-async"),
            run_once: true,
        };
        let mut ctx_async = open_daemon_context_with_config(&options_async, DaemonRuntimeConfig {
            async_shared_publication: true,
            slot_fairness_override: None,
        })
        .unwrap();
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let entered = Arc::new(AtomicBool::new(false));
        let gated_source: Arc<dyn RustResultSource> = Arc::new(GateRustResultSource {
            inner: Arc::clone(&real_shared),
            gate: Arc::clone(&gate),
            entered: Arc::clone(&entered),
            fail_publish: false,
        });
        ctx_async.sources = vec![Arc::clone(&gated_source)];
        let target = SharedPublishTarget {
            cache: ctx_async.cache.clone(),
            policy_id: ctx_async.policy.policy_id.clone(),
            publication: ctx_async.policy.publication.clone(),
            shared_policy: ctx_async.shared_policy.clone(),
            quorum_policy: ctx_async.quorum_policy.clone(),
            sources: ctx_async.sources.clone(),
        };
        ctx_async.async_shared_queue =
            Some(open_async_shared_queue(&root.path().join("state-async-gated"), target).unwrap());

        let resp_async = handle_request(&ctx_async, &req_async).unwrap();
        assert_eq!(resp_async.disposition, WrapperDisposition::Compiled);
        assert_eq!(resp_async.compiler_status, 0);
        assert!(resp_async.artifact_commit_complete);
        // Output is already committed on disk while the shared mirror gate is STILL closed!
        assert_eq!(fs::read(&output_async).unwrap(), b"async-shared-mirror-payload");

        // Release the mirror gate and flush the background queue.
        {
            let (lock, cv) = &*gate;
            let mut released = lock.lock().unwrap();
            *released = true;
            cv.notify_all();
        }
        let queue = ctx_async.async_shared_queue.as_ref().unwrap();
        queue.flush();
        let stats = queue.stats();
        assert!(entered.load(Ordering::SeqCst), "background worker must invoke shared mirror hook");
        assert_eq!(stats.remote_mirror_ok, 1);
        assert_eq!(stats.remote_mirror_errors, 0);

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let lookup = rt.block_on(real_shared.lookup(&action_ref_async, 4, 65_536)).unwrap();
        assert_eq!(lookup.candidates.len(), 1, "shared CAS must receive mirrored candidate");

        // Case 2: `async_shared_publication == false` -> preserves strict synchronous failure!
        let (policy_sync_path, req_sync, _action_ref_sync) = make_policy_and_request("sync", &output_sync);
        let options_sync = DaemonOptions {
            policy_path: policy_sync_path,
            state_dir: root.path().join("state-sync"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store-sync"),
            receipt_dir: root.path().join("receipts-sync"),
            run_once: true,
        };
        let mut ctx_sync = open_daemon_context_with_config(&options_sync, DaemonRuntimeConfig {
            async_shared_publication: false,
            slot_fairness_override: None,
        })
        .unwrap();
        assert!(ctx_sync.async_shared_queue.is_none());
        let failing_source: Arc<dyn RustResultSource> = Arc::new(GateRustResultSource {
            inner: Arc::clone(&real_shared),
            gate: Arc::clone(&gate),
            entered: Arc::new(AtomicBool::new(false)),
            fail_publish: true,
        });
        ctx_sync.sources = vec![failing_source];

        let resp_sync = handle_request(&ctx_sync, &req_sync).unwrap();
        assert_eq!(resp_sync.disposition, WrapperDisposition::Rejected);
        assert!(!resp_sync.artifact_commit_complete);
        assert_eq!(resp_sync.reason_codes, vec!["shared-cache-publication-failed".to_string()]);
        assert!(!output_sync.exists(), "strict sync failure must not commit staged outputs");
    }

    #[test]
    fn bwrap_runtime_ro_binds_cover_rustup_mantle_and_system_loader_paths_deterministically() {
        // 1. Pure `compiler_toolchain_root` classification.
        assert_eq!(
            compiler_toolchain_root(Path::new(
                "/home/alice/.rustup/toolchains/1.97.1-x86_64-unknown-linux-gnu/bin/rustc"
            )),
            Some(PathBuf::from("/home/alice/.rustup/toolchains/1.97.1-x86_64-unknown-linux-gnu"))
        );
        assert_eq!(
            compiler_toolchain_root(Path::new("/mantle/store/abc123-rustc-1.97/bin/rustc")),
            Some(PathBuf::from("/mantle/store/abc123-rustc-1.97"))
        );
        assert_eq!(compiler_toolchain_root(Path::new("/nix/store/abc123-rustc/bin/rustc")), None);
        assert_eq!(compiler_toolchain_root(Path::new("/usr/bin/rustc")), None);
        assert_eq!(compiler_toolchain_root(Path::new("/bin/rustc")), None);
        assert_eq!(compiler_toolchain_root(Path::new("/opt/rust/../etc/bin/rustc")), None);
        assert_eq!(compiler_toolchain_root(Path::new("relative/bin/rustc")), None);

        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_str().unwrap().to_string();
        let work_dir = root.path().join("work");
        let stage_root = root.path().join("stage");
        let toolchain_root = root.path().join(".rustup/toolchains/1.97.1-x86_64-unknown-linux-gnu");
        let toolchain_bin = toolchain_root.join("bin");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&stage_root).unwrap();
        fs::create_dir_all(&toolchain_bin).unwrap();
        let fake_rustc = toolchain_bin.join("rustc");
        fs::write(&fake_rustc, b"fake-rustc").unwrap();
        let fake_rustc_text = fake_rustc.to_str().unwrap().to_string();
        let fake_rustc_digest = hash_file_bounded(&fake_rustc, 1_024).unwrap();
        let toolchain_root_text = toolchain_root.to_str().unwrap().to_string();

        let bwrap_path = fs::canonicalize(find_test_executable(BWRAP_BASENAME)).unwrap();
        let bwrap_digest = hash_file_bounded(&bwrap_path, 64 * 1024 * 1024).unwrap();

        let mut readable_roots = vec!["/nix/store".to_string(), root_text.clone()];
        readable_roots.sort();
        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "bwrap-rustup-sysroot-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::Off,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots,
            writable_roots: vec![root_text],
            allowed_environment: Vec::new(),
            effects: crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            },
            limits: crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: 5_000,
                stdout_bytes: 4_096,
                stderr_bytes: 4_096,
                artifact_bytes: 1_048_576,
            },
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: bwrap_path.display().to_string(),
            sandbox_program_blake3: bwrap_digest,
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: false,
            local_writes_enabled: false,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: false,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: false,
            synthesize_cargo_contracts: false,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();

        // 2. Pure planner: standard FHS host with rustup toolchain.
        let fhs_rustup_binds = plan_bwrap_runtime_ro_binds(
            &policy,
            "/home/alice/.rustup/toolchains/1.97.1-x86_64-unknown-linux-gnu/bin/rustc",
            |path| {
                matches!(
                    path.to_str(),
                    Some(
                        "/lib"
                            | "/lib64"
                            | "/usr/lib"
                            | "/home/alice/.rustup/toolchains/1.97.1-x86_64-unknown-linux-gnu"
                    )
                )
            },
        );
        assert_eq!(fhs_rustup_binds, vec![
            "/home/alice/.rustup/toolchains/1.97.1-x86_64-unknown-linux-gnu",
            "/lib",
            "/lib64",
            "/usr/lib",
        ]);

        // 3. Pure planner: Mantle store compiler binds `/mantle/store` + existing loader dirs without
        //    emitting a duplicate nested bind for the child store entry.
        let mantle_binds = plan_bwrap_runtime_ro_binds(&policy, "/mantle/store/abc123-rustc/bin/rustc", |path| {
            matches!(path.to_str(), Some("/lib64" | "/mantle/store" | "/mantle/store/abc123-rustc"))
        });
        assert_eq!(mantle_binds, vec!["/lib64", "/mantle/store"]);

        // 4. Pure planner: NixOS host with rustup + nix-ld binds toolchain root, loader dirs, `/nix/store`,
        //    and `/run/current-system/sw/share/nix-ld`.
        let nixos_rustup_binds = plan_bwrap_runtime_ro_binds(
            &policy,
            "/home/alice/.rustup/toolchains/1.97.1-x86_64-unknown-linux-gnu/bin/rustc",
            |path| {
                matches!(
                    path.to_str(),
                    Some(
                        "/lib64"
                            | "/mantle/store"
                            | "/nix/store"
                            | "/run/current-system/sw/share/nix-ld"
                            | "/home/alice/.rustup/toolchains/1.97.1-x86_64-unknown-linux-gnu"
                    )
                )
            },
        );
        assert_eq!(nixos_rustup_binds, vec![
            "/home/alice/.rustup/toolchains/1.97.1-x86_64-unknown-linux-gnu",
            "/lib64",
            "/mantle/store",
            "/nix/store",
            "/run/current-system/sw/share/nix-ld",
        ]);

        // 5. Pure planner: `/nix/store` compiler keeps hermetic `/nix/store`-only binding.
        let nix_compiler_binds = plan_bwrap_runtime_ro_binds(&policy, "/nix/store/abc123-rustc/bin/rustc", |path| {
            matches!(path.to_str(), Some("/lib" | "/lib64" | "/usr/lib" | "/mantle/store" | "/nix/store"))
        });
        assert_eq!(nix_compiler_binds, vec!["/nix/store"]);

        // 6. Real `sandbox_command` argv generation binds toolchain root and skips redundant nested
        //    `--ro-bind` for the compiler binary inside it.
        let src_path = work_dir.join("lib.rs");
        fs::write(&src_path, "pub fn ok() {}\n").unwrap();
        let src_text = src_path.to_str().unwrap().to_string();
        let src_digest = hash_file_bounded(&src_path, 1_024).unwrap();
        let out_path = stage_root.join("libdemo.rlib");
        let args = vec!["--crate-type".to_string(), "lib".to_string(), src_text.clone()];
        let request = seal_wrapper_request(WrapperRequestInput {
            manifest_path: None,
            expected_manifest_ref: None,
            real_compiler_path: fake_rustc_text.clone(),
            arguments: args.clone(),
            admitted_environment: BTreeMap::new(),
            working_directory: work_dir.display().to_string(),
            output_contracts: vec![WrapperOutputContract {
                staged_relative_path: "libdemo.rlib".to_string(),
                destination_path: out_path.display().to_string(),
                kind: WrapperArtifactKind::File,
                max_bytes: 1_048_576,
                executable: false,
            }],
        })
        .unwrap();
        let declared_inputs = vec![
            DeclaredInput {
                role: "compiler".to_string(),
                path: fake_rustc_text.clone(),
                kind: DeclaredInputKind::File,
                digest_blake3: fake_rustc_digest.clone(),
            },
            DeclaredInput {
                role: "source".to_string(),
                path: src_text.clone(),
                kind: DeclaredInputKind::File,
                digest_blake3: src_digest,
            },
            DeclaredInput {
                role: "sysroot".to_string(),
                path: fake_rustc_text.clone(),
                kind: DeclaredInputKind::File,
                digest_blake3: fake_rustc_digest,
            },
        ];
        let command = sandbox_command(&policy, &request, &declared_inputs, &stage_root, &args).unwrap();
        let argv: Vec<String> = command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        let ro_binds: Vec<String> = argv
            .windows(3)
            .filter_map(|window| {
                if window[0] == "--ro-bind" && window[1] == window[2] {
                    Some(window[1].clone())
                } else {
                    None
                }
            })
            .collect();
        assert!(
            ro_binds.contains(&toolchain_root_text),
            "bwrap argv must --ro-bind rustup toolchain root {toolchain_root_text}: {ro_binds:?}"
        );
        assert!(
            !ro_binds.contains(&fake_rustc_text),
            "compiler binary inside bound toolchain root should not be redundantly re-bound: {ro_binds:?}"
        );
        assert!(ro_binds.contains(&src_text), "declared source file must be bound: {ro_binds:?}");
        for system_dir in SYSTEM_LOADER_RO_BIND_DIRS {
            if Path::new(system_dir).exists() {
                assert!(
                    ro_binds.iter().any(|bound| bound == system_dir),
                    "existing system loader/store dir {system_dir} must be bound: {ro_binds:?}"
                );
            }
        }
    }

    #[test]
    fn collect_sibling_rust_sources_is_sorted_bounded_and_blocks_symlink_escapes() {
        let root = tempfile::tempdir().unwrap();
        let crate_dir = root.path().join("my_crate");
        let src_dir = crate_dir.join("src");
        let nested_dir = src_dir.join("nested");
        let git_dir = src_dir.join(".git");
        let out_dir = src_dir.join("out_gen");
        let secret_dir = root.path().join("secret");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::create_dir_all(&git_dir).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        fs::create_dir_all(&secret_dir).unwrap();

        let lib_rs = src_dir.join("lib.rs");
        let zeta_rs = src_dir.join("zeta.rs");
        let alpha_rs = src_dir.join("alpha.rs");
        let nested_mod_rs = nested_dir.join("mod.rs");
        let nested_beta_rs = nested_dir.join("beta.rs");
        let secret_rs = secret_dir.join("secret.rs");
        fs::write(&lib_rs, "mod alpha;\nmod nested;\nmod zeta;\n").unwrap();
        fs::write(&zeta_rs, "pub fn z() -> u32 { 3 }\n").unwrap();
        fs::write(&alpha_rs, "pub fn a() -> u32 { 1 }\n").unwrap();
        fs::write(&nested_mod_rs, "pub mod beta;\n").unwrap();
        fs::write(&nested_beta_rs, "pub fn b() -> u32 { 2 }\n").unwrap();
        fs::write(src_dir.join("notes.txt"), "ignore non-rust file\n").unwrap();
        fs::write(git_dir.join("ignored.rs"), "pub fn vcs() {}\n").unwrap();
        fs::write(out_dir.join("generated.rs"), "pub fn gen() {}\n").unwrap();
        fs::write(&secret_rs, "pub fn secret() -> u32 { 999 }\n").unwrap();

        // Symlink escapes (both file and directory) MUST NOT be followed or collected.
        std::os::unix::fs::symlink(&secret_rs, src_dir.join("escape_file.rs")).unwrap();
        std::os::unix::fs::symlink(&secret_dir, src_dir.join("escape_dir")).unwrap();

        let readable_roots = vec![crate_dir.to_str().unwrap().to_string()];
        let collected = collect_sibling_rust_sources(
            &lib_rs,
            &readable_roots,
            Some(&out_dir),
            MAX_SYNTHESIZED_SOURCE_DEPTH,
            MAX_SYNTHESIZED_SOURCE_SCAN_ENTRIES,
            MAX_SYNTHESIZED_SIBLING_SOURCES,
        )
        .unwrap();
        assert_eq!(collected, vec![alpha_rs, nested_beta_rs, nested_mod_rs, zeta_rs]);

        // Depth bound fails closed cleanly.
        let depth_err = collect_sibling_rust_sources(
            &lib_rs,
            &readable_roots,
            Some(&out_dir),
            0,
            MAX_SYNTHESIZED_SOURCE_SCAN_ENTRIES,
            MAX_SYNTHESIZED_SIBLING_SOURCES,
        )
        .unwrap_err();
        assert!(matches!(depth_err, Error::Bound(ref code) if code == "rustc-wrapper-sibling-source-depth-exceeded"));

        // Sibling file count bound fails closed cleanly.
        let count_err = collect_sibling_rust_sources(
            &lib_rs,
            &readable_roots,
            Some(&out_dir),
            MAX_SYNTHESIZED_SOURCE_DEPTH,
            MAX_SYNTHESIZED_SOURCE_SCAN_ENTRIES,
            2,
        )
        .unwrap_err();
        assert!(matches!(count_err, Error::Bound(ref code) if code == "rustc-wrapper-sibling-source-limit-exceeded"));
    }

    #[test]
    fn synthesized_cargo_mode_compiles_and_caches_multifile_crate_with_sibling_invalidation() {
        const ARTIFACT_LIMIT_BYTES: u64 = 64 * 1024 * 1024;
        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_str().unwrap().to_string();
        let work_dir = root.path().join("work");
        let src_dir = work_dir.join("src");
        let sub_dir = src_dir.join("sub");
        let deps_dir = work_dir.join("target/debug/deps");
        let secret_dir = root.path().join("secret");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::create_dir_all(&deps_dir).unwrap();
        fs::create_dir_all(&secret_dir).unwrap();

        let bwrap_path = fs::canonicalize(find_test_executable(BWRAP_BASENAME)).unwrap();
        let bwrap_digest = hash_file_bounded(&bwrap_path, ARTIFACT_LIMIT_BYTES).unwrap();

        // Prefer a real rustup toolchain `rustc` when installed (exercising BOTH Bug #1 and Bug #2
        // together inside real `bwrap`); otherwise fall back to canonical `rustc` on `PATH`.
        let rustup_rustc = Command::new("rustup")
            .args(["which", "rustc"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|text| PathBuf::from(text.trim()))
            .filter(|path| path.is_file());
        let rustc_path = match rustup_rustc {
            Some(path) => fs::canonicalize(path).unwrap(),
            None => fs::canonicalize(find_test_executable("rustc")).unwrap(),
        };
        let rustc_text = rustc_path.to_str().unwrap().to_string();

        let lib_rs = src_dir.join("lib.rs");
        let helper_rs = src_dir.join("helper.rs");
        let sub_mod_rs = sub_dir.join("mod.rs");
        let secret_rs = secret_dir.join("secret.rs");
        fs::write(&lib_rs, "mod helper;\nmod sub;\npub fn answer() -> u32 { helper::base() + sub::offset() }\n")
            .unwrap();
        fs::write(&helper_rs, "pub fn base() -> u32 { 40 }\n").unwrap();
        fs::write(&sub_mod_rs, "pub fn offset() -> u32 { 2 }\n").unwrap();
        fs::write(&secret_rs, "pub fn leaked() -> u32 { 999 }\n").unwrap();
        std::os::unix::fs::symlink(&secret_rs, src_dir.join("escape.rs")).unwrap();

        let mut readable_roots = vec!["/nix/store".to_string(), root_text.clone()];
        if let Some(toolchain_root) = compiler_toolchain_root(&rustc_path)
            && let Some(tc_text) = toolchain_root.to_str()
        {
            readable_roots.push(tc_text.to_string());
        }
        readable_roots.sort();
        readable_roots.dedup();

        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "synth-multifile-rustup-bwrap-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::LocalReadWrite,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots,
            writable_roots: vec![root_text],
            allowed_environment: Vec::new(),
            effects: crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            },
            limits: crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: 30_000,
                stdout_bytes: 65_536,
                stderr_bytes: 65_536,
                artifact_bytes: ARTIFACT_LIMIT_BYTES,
            },
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: bwrap_path.display().to_string(),
            sandbox_program_blake3: bwrap_digest,
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: true,
            local_writes_enabled: true,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: true,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: true,
            synthesize_cargo_contracts: true,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();

        let options = DaemonOptions {
            policy_path: write_policy_fixture(root.path(), &policy),
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };
        let context = open_daemon_context(&options).unwrap();

        let synth_args = vec![
            "--crate-name".to_string(),
            "multifile_demo".to_string(),
            "--crate-type".to_string(),
            "lib".to_string(),
            "--emit=dep-info,metadata,link".to_string(),
            "-C".to_string(),
            "extra-filename=-abc123".to_string(),
            "--out-dir".to_string(),
            deps_dir.display().to_string(),
            lib_rs.display().to_string(),
        ];
        let synth_outputs =
            synthesize_cargo_output_contracts(&synth_args, work_dir.to_str().unwrap(), ARTIFACT_LIMIT_BYTES).unwrap();
        let req = seal_wrapper_request(WrapperRequestInput {
            manifest_path: None,
            expected_manifest_ref: None,
            real_compiler_path: rustc_text,
            arguments: synth_args,
            admitted_environment: BTreeMap::new(),
            working_directory: work_dir.display().to_string(),
            output_contracts: synth_outputs,
        })
        .unwrap();

        // Run 1: Cold cache MISS compiles multi-file crate (`lib.rs` + `helper.rs` + `sub/mod.rs`) inside
        // bwrap.
        let miss = handle_request(&context, &req).unwrap();
        assert_eq!(miss.disposition, WrapperDisposition::Compiled, "stderr={}", String::from_utf8_lossy(&miss.stderr));
        assert_eq!(miss.compiler_status, 0, "stderr={}", String::from_utf8_lossy(&miss.stderr));
        assert!(miss.artifact_commit_complete);
        let rlib_path = deps_dir.join("libmultifile_demo-abc123.rlib");
        assert!(rlib_path.is_file());
        let rlib_v1 = fs::read(&rlib_path).unwrap();

        // Run 2: Identical multi-file inputs MUST hit local cache.
        let hit = handle_request(&context, &req).unwrap();
        assert_eq!(hit.disposition, WrapperDisposition::LocalHit, "{hit:?}");
        assert_eq!(fs::read(&rlib_path).unwrap(), rlib_v1);

        // Run 3: Mutating ONLY sibling `src/helper.rs` (leaving `src/lib.rs` untouched!) MUST
        // invalidate the cache key and recompile.
        fs::write(&helper_rs, "pub fn base() -> u32 { 100 }\n").unwrap();
        let miss_v2 = handle_request(&context, &req).unwrap();
        assert_eq!(
            miss_v2.disposition,
            WrapperDisposition::Compiled,
            "sibling edit must invalidate cache, got {miss_v2:?}"
        );
        assert_eq!(miss_v2.compiler_status, 0, "stderr={}", String::from_utf8_lossy(&miss_v2.stderr));

        // Run 4: Subsequent run with updated sibling MUST serve a LocalHit.
        let hit_v2 = handle_request(&context, &req).unwrap();
        assert_eq!(hit_v2.disposition, WrapperDisposition::LocalHit, "{hit_v2:?}");
    }

    #[test]
    fn shared_cache_publish_failure_commits_outputs_and_serves_local_hit() {
        const ARTIFACT_LIMIT_BYTES: u64 = 16 * 1024 * 1024;
        let root = tempfile::TempDir::new().unwrap();
        let root_text = root.path().to_str().unwrap().to_string();
        let work_dir = root.path().join("crate");
        let src_dir = work_dir.join("src");
        let deps_dir = work_dir.join("target/debug/deps");
        let shared_root = root.path().join("shared-cas");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&deps_dir).unwrap();
        fs::create_dir_all(&shared_root).unwrap();

        let bwrap_path = fs::canonicalize(find_test_executable(BWRAP_BASENAME)).unwrap();
        let bwrap_digest = hash_file_bounded(&bwrap_path, ARTIFACT_LIMIT_BYTES).unwrap();
        let rustup_rustc = Command::new("rustup")
            .args(["which", "rustc"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|text| PathBuf::from(text.trim()))
            .filter(|path| path.is_file());
        let rustc_path = match rustup_rustc {
            Some(path) => fs::canonicalize(path).unwrap(),
            None => fs::canonicalize(find_test_executable("rustc")).unwrap(),
        };
        let rustc_text = rustc_path.to_str().unwrap().to_string();

        let lib_rs = src_dir.join("lib.rs");
        fs::write(&lib_rs, "pub fn answer() -> u32 { 42 }\n").unwrap();

        let mut readable_roots = vec!["/nix/store".to_string(), root_text.clone()];
        if let Some(toolchain_root) = compiler_toolchain_root(&rustc_path)
            && let Some(tc_text) = toolchain_root.to_str()
        {
            readable_roots.push(tc_text.to_string());
        }
        readable_roots.sort();
        readable_roots.dedup();

        let shared_source = DirectoryRustResultSource::open(shared_root.clone(), true).unwrap();
        let signing_key = SigningKey::from_bytes(&[7u8; SIGNING_KEY_BYTES]);
        let missing_key_path = root.path().join("missing-iroh-secret.key");
        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "shared-publish-degraded-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::SharedReadWrite,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots,
            writable_roots: vec![root_text],
            allowed_environment: Vec::new(),
            effects: crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            },
            limits: crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: 30_000,
                stdout_bytes: 65_536,
                stderr_bytes: 65_536,
                artifact_bytes: ARTIFACT_LIMIT_BYTES,
            },
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: bwrap_path.display().to_string(),
            sandbox_program_blake3: bwrap_digest,
            result_sources: vec![crunch_rust_cache_core::wrapper::WrapperResultSourcePolicy {
                priority: 0,
                source_id: shared_source.source_id().to_string(),
                kind: crunch_rust_cache_core::wrapper::WrapperResultSourceKind::Directory,
                endpoint: shared_root.display().to_string(),
            }],
            shared_trust_policy: Some(crunch_rust_cache_core::shared::RustResultTrustPolicy {
                schema: crunch_rust_cache_core::shared::SHARED_RUST_TRUST_POLICY_SCHEMA.to_string(),
                policy_id: "shared-publish-degraded-trust-v1".to_string(),
                accepted_producer_policy_ids: vec!["shared-publish-degraded-v1".to_string()],
                trusted_keys: vec![crunch_rust_cache_core::shared::TrustedRustResultKey {
                    signer_name: "degraded-test".to_string(),
                    verifier_key_hex: data_encoding::HEXLOWER.encode(signing_key.verifying_key().as_bytes()),
                }],
            }),
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: true,
                source_id: Some(shared_source.source_id().to_string()),
                signer_name: Some("degraded-test".to_string()),
                signing_key_path: Some(missing_key_path.display().to_string()),
            },
            local_reads_enabled: true,
            local_writes_enabled: true,
            shared_reads_enabled: true,
            shared_writes_enabled: true,
            redact_environment_values: true,
            canonical_remap_enabled: true,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: true,
            synthesize_cargo_contracts: true,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();

        let options = DaemonOptions {
            policy_path: write_policy_fixture(root.path(), &policy),
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };
        let context = open_daemon_context(&options).unwrap();

        let synth_args = vec![
            "--crate-name".to_string(),
            "degraded_pub_demo".to_string(),
            "--crate-type".to_string(),
            "lib".to_string(),
            "--emit=dep-info,metadata,link".to_string(),
            "-C".to_string(),
            "extra-filename=-def456".to_string(),
            "--out-dir".to_string(),
            deps_dir.display().to_string(),
            lib_rs.display().to_string(),
        ];
        let synth_outputs =
            synthesize_cargo_output_contracts(&synth_args, work_dir.to_str().unwrap(), ARTIFACT_LIMIT_BYTES).unwrap();
        let req = seal_wrapper_request(WrapperRequestInput {
            manifest_path: None,
            expected_manifest_ref: None,
            real_compiler_path: rustc_text,
            arguments: synth_args,
            admitted_environment: BTreeMap::new(),
            working_directory: work_dir.display().to_string(),
            output_contracts: synth_outputs,
        })
        .unwrap();

        // Run 1: Even when shared publication fails (missing signing key), staged outputs MUST be
        // committed and disposition MUST be Compiled (not Bypass) with degraded reason code.
        let miss = handle_request(&context, &req).unwrap();
        assert_eq!(miss.disposition, WrapperDisposition::Compiled, "stderr={}", String::from_utf8_lossy(&miss.stderr));
        assert_eq!(miss.compiler_status, 0, "stderr={}", String::from_utf8_lossy(&miss.stderr));
        assert!(miss.artifact_commit_complete);
        assert_eq!(miss.reason_codes, vec!["compiled-shared-publish-degraded".to_string()]);
        let rlib_path = deps_dir.join("libdegraded_pub_demo-def456.rlib");
        assert!(rlib_path.is_file(), "committed rlib must exist after degraded shared publish");

        // Run 2: Subsequent invocation MUST hit local cache with zero compiler execution.
        fs::remove_file(&rlib_path).unwrap();
        let hit = handle_request(&context, &req).unwrap();
        assert_eq!(hit.disposition, WrapperDisposition::LocalHit, "{hit:?}");
        assert_eq!(hit.reason_codes, vec!["local-cache-hit".to_string()]);
        assert!(rlib_path.is_file(), "local-hit must restore rlib");
    }

    #[test]
    fn synthesized_cargo_mode_hits_cache_across_distinct_target_dirs_with_readme_env_and_linker() {
        const ARTIFACT_LIMIT_BYTES: u64 = 64 * 1024 * 1024;
        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_str().unwrap().to_string();
        let crate_dir = root.path().join("crate");
        let src_dir = crate_dir.join("src");
        let cold_deps = root.path().join("target-cold/release/deps");
        let warm_deps = root.path().join("target-warm/release/deps");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&cold_deps).unwrap();
        fs::create_dir_all(&warm_deps).unwrap();

        let bwrap_path = fs::canonicalize(find_test_executable(BWRAP_BASENAME)).unwrap();
        let bwrap_digest = hash_file_bounded(&bwrap_path, ARTIFACT_LIMIT_BYTES).unwrap();
        let rustup_rustc = Command::new("rustup")
            .args(["which", "rustc"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|text| PathBuf::from(text.trim()))
            .filter(|path| path.is_file());
        let rustc_path = match rustup_rustc {
            Some(path) => fs::canonicalize(path).unwrap(),
            None => fs::canonicalize(find_test_executable("rustc")).unwrap(),
        };
        let rustc_text = rustc_path.to_str().unwrap().to_string();

        fs::write(crate_dir.join("Cargo.toml"), "[package]\nname = \"cross_dir\"\nversion = \"0.1.0\"\n").unwrap();
        fs::write(crate_dir.join("README.md"), "# Cross Dir Crate\n").unwrap();
        let lib_rs = src_dir.join("lib.rs");
        fs::write(
            &lib_rs,
            "#![doc = include_str!(\"../README.md\")]\npub fn ver() -> &'static str { env!(\"CARGO_PKG_VERSION\") }\n",
        )
        .unwrap();

        let mut readable_roots = vec!["/mantle/store".to_string(), "/nix/store".to_string(), root_text.clone()];
        if let Some(toolchain_root) = compiler_toolchain_root(&rustc_path)
            && let Some(tc_text) = toolchain_root.to_str()
        {
            readable_roots.push(tc_text.to_string());
        }
        readable_roots.sort();
        readable_roots.dedup();

        let policy = WrapperDaemonPolicy {
            schema: crunch_rust_cache_core::wrapper::WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "cross-target-dir-v1".to_string(),
            cache_mode: crunch_rust_cache_core::wrapper::WrapperCacheMode::LocalReadWrite,
            failure_mode: WrapperFailureMode::FailClosed,
            socket_path: root.path().join("daemon.sock").display().to_string(),
            allowed_peer_uids: vec![unsafe { libc::geteuid() }],
            readable_roots,
            writable_roots: vec![root_text],
            allowed_environment: vec!["PATH".to_string()],
            effects: crunch_rust_cache_core::wrapper::WrapperEffectPolicy {
                filesystem: crunch_rust_cache_core::wrapper::FilesystemEffect::DeclaredRoots,
                network: crunch_rust_cache_core::wrapper::NetworkEffect::Deny,
                clock: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
                randomness: crunch_rust_cache_core::wrapper::AmbientEffect::Allow,
            },
            limits: crunch_rust_cache_core::wrapper::WrapperResourceLimits {
                elapsed_millis: 30_000,
                stdout_bytes: 65_536,
                stderr_bytes: 65_536,
                artifact_bytes: ARTIFACT_LIMIT_BYTES,
            },
            max_request_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: crunch_rust_cache_core::wrapper::MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 1,
            sandbox_program: bwrap_path.display().to_string(),
            sandbox_program_blake3: bwrap_digest,
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: crunch_rust_cache_core::wrapper::WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: true,
            local_writes_enabled: true,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: false,
            entropy_gate_policy: ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: false,
            synthesize_cargo_contracts: true,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();

        let options = DaemonOptions {
            policy_path: write_policy_fixture(root.path(), &policy),
            state_dir: root.path().join("state"),
            backend: crunch_store::StoreBackend::Snix,
            store_output_dir: root.path().join("store"),
            receipt_dir: root.path().join("receipts"),
            run_once: true,
        };
        let context = open_daemon_context(&options).unwrap();

        let make_req = |deps_dir: &Path| {
            let args = vec![
                "--crate-name".to_string(),
                "cross_dir".to_string(),
                "--crate-type".to_string(),
                "lib".to_string(),
                "--emit=dep-info,metadata,link".to_string(),
                "-C".to_string(),
                "extra-filename=-abc999".to_string(),
                "--out-dir".to_string(),
                deps_dir.display().to_string(),
                "-L".to_string(),
                format!("dependency={}", deps_dir.display()),
                lib_rs.display().to_string(),
            ];
            let outputs =
                synthesize_cargo_output_contracts(&args, crate_dir.to_str().unwrap(), ARTIFACT_LIMIT_BYTES).unwrap();
            let env = BTreeMap::from([
                ("CARGO_MANIFEST_DIR".to_string(), crate_dir.display().to_string()),
                ("CARGO_PKG_VERSION".to_string(), "0.1.0".to_string()),
            ]);
            seal_wrapper_request(WrapperRequestInput {
                manifest_path: None,
                expected_manifest_ref: None,
                real_compiler_path: rustc_text.clone(),
                arguments: args,
                admitted_environment: env,
                working_directory: crate_dir.display().to_string(),
                output_contracts: outputs,
            })
            .unwrap()
        };

        // Run 1 (cold): compiles with ../README.md + CARGO_PKG_VERSION into target-cold.
        let cold = handle_request(&context, &make_req(&cold_deps)).unwrap();
        assert_eq!(cold.disposition, WrapperDisposition::Compiled, "stderr={}", String::from_utf8_lossy(&cold.stderr));
        assert_eq!(cold.compiler_status, 0, "stderr={}", String::from_utf8_lossy(&cold.stderr));
        let cold_rlib = fs::read(cold_deps.join("libcross_dir-abc999.rlib")).unwrap();

        // Add an unrelated sibling .rlib into target-warm/release/deps to prove parallel siblings
        // never poison the cache key.
        fs::write(warm_deps.join("libunrelated-000.rlib"), b"unrelated").unwrap();

        // Run 2 (warm): completely fresh target-warm MUST serve LocalHit with byte-identical rlib.
        let warm = handle_request(&context, &make_req(&warm_deps)).unwrap();
        assert_eq!(warm.disposition, WrapperDisposition::LocalHit, "{warm:?}");
        assert_eq!(fs::read(warm_deps.join("libcross_dir-abc999.rlib")).unwrap(), cold_rlib);
        let warm_dep = fs::read_to_string(warm_deps.join("cross_dir-abc999.d")).unwrap();
        assert!(
            warm_dep.contains(&warm_deps.display().to_string()),
            "dep-info must relocalize to warm target dir: {warm_dep}"
        );
    }
}
