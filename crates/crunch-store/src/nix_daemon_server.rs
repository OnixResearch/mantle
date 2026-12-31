//! Native Nix worker-protocol (`nix-daemon`) Unix-domain-socket server backed by Mantle's
//! [`StoreHandle`].
//!
//! Unpatched Nix clients (`nix --store unix:///...`, `nix-direnv`, `devenv`, `nh`, `cachix`,
//! `iets --builder unix:///...`) can speak the authentic binary worker protocol (up to 1.37)
//! directly to Mantle with no C++ `nix-daemon` in the loop.
//!
//! Read-side opcodes delegate to the existing [`NixRemoteService`] (Verus-backed `StoreHandle`
//! lookups, `host_store_root` read-through, and `MultiCacheClient` substitution), so the gRPC and
//! Unix-socket front-ends share one semantics. Write-side opcodes (`wopAddToStoreNar`,
//! `wopAddMultipleToStore`) verify the NAR SHA-256/size before ingesting into the castore and
//! persisting `PathInfo`. `wopBuildDerivation` is forwarded to an optional
//! [`BuildDerivationHook`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::io::Cursor;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::StreamExt;
use nix_compat::derivation::Derivation;
use nix_compat::narinfo::NarInfo;
use nix_compat::narinfo::Signature;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::nixbase32;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::StorePathRef;
use sha2::Digest as _;
use sha2::Sha256;
use snix_castore::Node;
use snix_store::nar::ingest_nar_and_hash;
use snix_store::path_info::PathInfo;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::io::BufWriter;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tonic::Request;
use tonic::Status;

use crate::Error as StoreError;
use crate::StoreHandle;
use crate::export_castore_to_disk;
use crate::nix_grpc_server::BuildDerivationHook;
use crate::nix_grpc_server::BuildDerivationHookRequest;
use crate::nix_grpc_server::NixGrpcServerConfig;
use crate::nix_grpc_server::NixRemoteService;
use crate::nix_grpc_server::WireBasicDerivation;
use crate::nix_grpc_server::WireBasicDerivationOutput;
use crate::nix_grpc_server::WireBuildResult;
use crate::nix_grpc_server::WireUnkeyedValidPathInfo;
use crate::nix_grpc_server::WireValidPathInfo;
use crate::nix_grpc_server::decode_valid_path_info;
use crate::nix_grpc_server::encode_basic_derivation;
use crate::nix_grpc_server::proto::FetchNarsRequest;
use crate::nix_grpc_server::proto::QueryMissingRequest;
use crate::nix_grpc_server::proto::QueryPathInfosRequest;
use crate::nix_grpc_server::proto::QueryValidPathsRequest;
use crate::nix_grpc_server::proto::nix_remote_server::NixRemote;

// ── Protocol constants ───────────────────────────────────────────────────────

/// Client hello magic (`"cxin"`).
pub const WORKER_MAGIC_1: u64 = 0x6e69_7863;
/// Server hello magic (`"oixd"`).
pub const WORKER_MAGIC_2: u64 = 0x6478_696f;
/// Highest worker protocol version spoken by this server (1.37).
pub const SERVER_PROTOCOL_VERSION: u64 = (1 << 8) | 37;
/// Oldest client protocol minor accepted (framed NAR uploads require >= 1.23).
pub const MIN_CLIENT_PROTOCOL_MINOR: u64 = 23;
/// Daemon version string reported to clients at protocol >= 1.33.
pub const DAEMON_VERSION: &str = "mantle 0.1.0 (nix-compat 2.36.0)";

/// Log-line stderr frame.
pub const STDERR_NEXT: u64 = 0x6f6c_6d67;
/// End-of-work stderr frame; the opcode reply payload follows.
pub const STDERR_LAST: u64 = 0x616c_7473;
/// Error stderr frame.
pub const STDERR_ERROR: u64 = 0x6378_7470;

/// Worker opcodes understood by [`start_nix_daemon_server`].
pub mod opcode {
    pub const IS_VALID_PATH: u64 = 1;
    pub const QUERY_REFERRERS: u64 = 6;
    pub const BUILD_PATHS: u64 = 9;
    pub const ENSURE_PATH: u64 = 10;
    pub const ADD_TEMP_ROOT: u64 = 11;
    pub const ADD_INDIRECT_ROOT: u64 = 12;
    pub const FIND_ROOTS: u64 = 14;
    pub const SET_OPTIONS: u64 = 19;
    pub const QUERY_PATH_INFO: u64 = 26;
    pub const QUERY_PATH_FROM_HASH_PART: u64 = 29;
    pub const QUERY_SUBSTITUTABLE_PATH_INFOS: u64 = 30;
    pub const QUERY_VALID_PATHS: u64 = 31;
    pub const QUERY_SUBSTITUTABLE_PATHS: u64 = 32;
    pub const QUERY_VALID_DERIVERS: u64 = 33;
    pub const BUILD_DERIVATION: u64 = 36;
    pub const NAR_FROM_PATH: u64 = 38;
    pub const ADD_TO_STORE_NAR: u64 = 39;
    pub const QUERY_MISSING: u64 = 40;
    pub const QUERY_DERIVATION_OUTPUT_MAP: u64 = 41;
    pub const ADD_MULTIPLE_TO_STORE: u64 = 44;
    pub const BUILD_PATHS_WITH_RESULTS: u64 = 46;
    pub const ADD_PERM_ROOT: u64 = 47;
}

const MAX_WIRE_STRING_BYTES: u64 = 64 * 1024 * 1024;
const MAX_WIRE_LIST_ITEMS: u64 = 1_048_576;
const MAX_FRAMED_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ADD_MULTIPLE_ENTRIES: u64 = 65_536;
const DEFAULT_MAX_QUERY_REFERRERS_SCAN: usize = 50_000;
const MAX_PERM_ROOT_PATH_BYTES: usize = 240;
const PERM_ROOT_REASON_PREFIX: &str = "perm-root:";
const INDIRECT_ROOT_REASON_PREFIX: &str = "indirect-root:";
const BUILD_MODE_REPAIR: u64 = 1;
const NIX_HASH_PART_LEN: usize = 32;
const PLACEHOLDER_DRV_HASH: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
const DEFAULT_DAEMON_SOCKET_MODE: u32 = 0o600;
const MAX_DAEMON_CONCURRENT_CONNECTIONS: usize = 128;
const DEFAULT_DAEMON_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Allowlist of safe Nix settings that untrusted clients are permitted to override via
/// `wopSetOptions`. Any setting outside this allowlist (such as `substituters`,
/// `trusted-public-keys`, `binary-caches`, `trusted-substituters`, `sandbox`, `sandbox-paths`,
/// `extra-sandbox-paths`, `trusted-users`, `require-sigs`, `system-features`, `builders`,
/// `post-build-hook`, `plugin-files`, etc.) is rejected or ignored according to
/// [`UntrustedOptionPolicy`] and never applied to connection state.
pub const UNTRUSTED_ALLOWED_SETTINGS: &[&str] = &[
    "keep-failed",
    "build-keep-failed",
    "keep-going",
    "build-keep-going",
    "try-fallback",
    "fallback",
    "build-fallback",
    "max-build-log-size",
    "max-silent-time",
    "build-max-silent-time",
    "build-timeout",
    "timeout",
    "verbosity",
    "cores",
    "build-cores",
    "max-jobs",
    "build-max-jobs",
    "builders-use-substitutes",
    "show-trace",
    "print-build-logs",
];

fn normalize_setting_name(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace('_', "-")
}

/// Returns `true` if `name` is in the allowlist of Nix settings that untrusted clients may
/// override via `wopSetOptions` (case-insensitive, normalizing `_` to `-`).
#[must_use]
pub fn is_untrusted_allowed_setting(name: &str) -> bool {
    let normalized = normalize_setting_name(name);
    UNTRUSTED_ALLOWED_SETTINGS.contains(&normalized.as_str())
}

/// Returns `true` if `name` is restricted to trusted clients (i.e. not present in
/// [`UNTRUSTED_ALLOWED_SETTINGS`]).
#[must_use]
pub fn is_restricted_setting(name: &str) -> bool {
    !is_untrusted_allowed_setting(name)
}

/// How the daemon handles an untrusted client attempting to override a non-allowlisted setting in
/// `wopSetOptions`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum UntrustedOptionPolicy {
    /// Fail closed: reject the `SetOptions` request with `STDERR_ERROR` (explicit opt-in strict
    /// mode).
    Reject,
    /// Ignore non-allowlisted settings while emitting a `STDERR_NEXT` warning line per ignored
    /// key and never storing them in connection state (matches upstream Nix daemon compatibility
    /// mode; default).
    #[default]
    WarnAndIgnore,
}

/// Socket-level security policy for [`start_nix_daemon_server_with_policy`].
#[derive(Clone, Debug)]
pub struct NixDaemonSecurityPolicy {
    /// File permissions applied to the bound Unix socket (default: `0o600`).
    pub socket_mode: u32,
    /// Optional explicit UID allowlist verified via `SO_PEERCRED` (default: owner UID + root `0`).
    pub allowed_uids: Option<Vec<u32>>,
    /// Optional explicit UID allowlist granted trusted-client status (default: owner UID + root `0`
    /// when [`NixDaemonServerConfig::trusted`] is `true`; ignored when `config.trusted` is
    /// `false`).
    pub trusted_uids: Option<Vec<u32>>,
    /// Policy when an untrusted client sends non-allowlisted setting overrides in `wopSetOptions`
    /// (default: [`UntrustedOptionPolicy::WarnAndIgnore`]).
    pub untrusted_option_policy: UntrustedOptionPolicy,
    /// Trusted Ed25519 public keys (`<name>:<base64>`) used to verify signatures on paths
    /// uploaded by untrusted clients via `wopAddToStoreNar` / `wopAddMultipleToStore`
    /// (default: empty, fail-closed).
    pub trusted_public_keys: Vec<String>,
    /// Maximum concurrent client connections permitted (default: 128).
    pub max_connections: usize,
    /// Maximum time allowed for client protocol handshake (default: 15s).
    pub handshake_timeout: Duration,
    /// Maximum number of `PathInfo` entries scanned by `wopQueryReferrers` (default: 50,000).
    pub max_referrers_scan: usize,
}

impl Default for NixDaemonSecurityPolicy {
    fn default() -> Self {
        Self {
            socket_mode: DEFAULT_DAEMON_SOCKET_MODE,
            allowed_uids: None,
            trusted_uids: None,
            untrusted_option_policy: UntrustedOptionPolicy::default(),
            trusted_public_keys: Vec::new(),
            max_connections: MAX_DAEMON_CONCURRENT_CONNECTIONS,
            handshake_timeout: DEFAULT_DAEMON_HANDSHAKE_TIMEOUT,
            max_referrers_scan: DEFAULT_MAX_QUERY_REFERRERS_SCAN,
        }
    }
}

fn resolve_daemon_allowed_uids(configured: Option<&[u32]>) -> BTreeSet<u32> {
    if let Some(uids) = configured {
        return uids.iter().copied().collect();
    }
    let mut allowed = BTreeSet::new();
    allowed.insert(0);
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` has no preconditions and returns the caller's effective UID.
        allowed.insert(unsafe { libc::geteuid() });
    }
    allowed
}

fn daemon_peer_uid_allowed(stream: &UnixStream, allowed_uids: &BTreeSet<u32>) -> bool {
    match stream.peer_cred() {
        Ok(cred) => allowed_uids.contains(&cred.uid()),
        Err(_) => false,
    }
}

const fn proto_minor(version: u64) -> u64 {
    version & 0xff
}

// ── Public configuration / handle ────────────────────────────────────────────

/// Configuration for [`start_nix_daemon_server`].
#[derive(Clone, Debug)]
pub struct NixDaemonServerConfig {
    /// Unix-domain socket path to bind (stale sockets at this path are replaced).
    pub socket_path: PathBuf,
    /// Logical store prefix (typically `"/nix/store"`).
    pub store_dir: String,
    /// Whether connecting clients are reported as trusted (`1`) or untrusted (`2`).
    pub trusted: bool,
    /// Optional binary cache substituter URLs (`http://`, `https://`, `file://`, or local dirs).
    pub substituters: Vec<String>,
    /// Optional trusted Ed25519 public keys (`<name>:<base64>`) for substituter verification.
    pub trusted_public_keys: Vec<String>,
    /// Optional host store directory used as read-through fallback and materialization target.
    pub host_store_root: Option<PathBuf>,
    /// Optional derivation build log directory.
    pub build_logs_dir: Option<PathBuf>,
}

impl Default for NixDaemonServerConfig {
    fn default() -> Self {
        Self {
            socket_path: Self::default_socket_path(),
            store_dir: "/nix/store".to_string(),
            trusted: true,
            substituters: Vec::new(),
            trusted_public_keys: Vec::new(),
            host_store_root: None,
            build_logs_dir: None,
        }
    }
}

impl NixDaemonServerConfig {
    /// `$XDG_RUNTIME_DIR/mantle-nix-daemon.sock`, falling back to the system temp dir.
    #[must_use]
    pub fn default_socket_path() -> PathBuf {
        std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|dir| !dir.is_empty())
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join("mantle-nix-daemon.sock")
    }

    /// Default configuration using `store`'s store prefix.
    #[must_use]
    pub fn for_store(store: &StoreHandle) -> Self {
        Self {
            store_dir: store.store_dir().to_string(),
            ..Self::default()
        }
    }

    /// Convert into the equivalent [`NixGrpcServerConfig`] shared with the gRPC remote store and
    /// [`BuildDerivationHook`] builders.
    #[must_use]
    pub fn grpc_config(&self) -> NixGrpcServerConfig {
        NixGrpcServerConfig {
            store_dir: self.store_dir.clone(),
            trusted: self.trusted,
            substituters: self.substituters.clone(),
            trusted_public_keys: self.trusted_public_keys.clone(),
            host_store_root: self.host_store_root.clone(),
            build_logs_dir: self.build_logs_dir.clone(),
        }
    }
}

/// Handle to a running background Nix worker-protocol Unix-socket server.
pub struct NixDaemonServerHandle {
    socket_path: PathBuf,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl NixDaemonServerHandle {
    /// Bound Unix socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// `unix:///...` store URL suitable for `nix --store` / `iets --builder`.
    #[must_use]
    pub fn unix_url(&self) -> String {
        format!("unix://{}", self.socket_path.display())
    }

    /// Stop accepting connections, abort in-flight connections, and remove the socket file.
    pub async fn shutdown(mut self) -> Result<(), StoreError> {
        if let Some(task) = self.task.take() {
            task.abort();
            match task.await {
                Ok(()) => {}
                Err(err) if err.is_cancelled() => {}
                Err(err) => return Err(StoreError::Store(format!("nix daemon server task panicked: {err}"))),
            }
        }
        remove_socket_file(&self.socket_path)
    }
}

impl Drop for NixDaemonServerHandle {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = remove_socket_file(&self.socket_path);
        }
    }
}

fn remove_socket_file(path: &Path) -> Result<(), StoreError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(StoreError::Store(format!("removing nix daemon socket '{}': {err}", path.display()))),
    }
}

fn prepare_socket_path(path: &Path) -> Result<(), StoreError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| {
            StoreError::Store(format!("creating nix daemon socket dir '{}': {err}", parent.display()))
        })?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            use std::os::unix::fs::FileTypeExt;
            if meta.file_type().is_socket() {
                remove_socket_file(path)
            } else {
                Err(StoreError::Store(format!(
                    "nix daemon socket path '{}' exists and is not a socket",
                    path.display()
                )))
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(StoreError::Store(format!("inspecting nix daemon socket path '{}': {err}", path.display()))),
    }
}

/// Bind `config.socket_path` and serve the Nix worker protocol backed by `store` in the
/// background. An optional `build_hook` executes `wopBuildDerivation`.
pub async fn start_nix_daemon_server(
    store: StoreHandle,
    config: NixDaemonServerConfig,
    build_hook: Option<Arc<dyn BuildDerivationHook>>,
) -> Result<NixDaemonServerHandle, StoreError> {
    start_nix_daemon_server_with_arc(Arc::new(store), config, build_hook).await
}

/// Bind `config.socket_path` and serve the Nix worker protocol backed by a shared
/// `Arc<StoreHandle>` (so the server and its [`BuildDerivationHook`] can share one opened store
/// handle).
pub async fn start_nix_daemon_server_with_arc(
    store: Arc<StoreHandle>,
    config: NixDaemonServerConfig,
    build_hook: Option<Arc<dyn BuildDerivationHook>>,
) -> Result<NixDaemonServerHandle, StoreError> {
    start_nix_daemon_server_with_policy(store, config, build_hook, NixDaemonSecurityPolicy::default()).await
}

/// Bind `config.socket_path` and serve the Nix worker protocol with explicit
/// [`NixDaemonSecurityPolicy`] (socket mode, `SO_PEERCRED` UID allowlist, bounded connections,
/// and handshake timeout).
pub async fn start_nix_daemon_server_with_policy(
    store: Arc<StoreHandle>,
    config: NixDaemonServerConfig,
    build_hook: Option<Arc<dyn BuildDerivationHook>>,
    security: NixDaemonSecurityPolicy,
) -> Result<NixDaemonServerHandle, StoreError> {
    if config.store_dir.is_empty() || !config.store_dir.starts_with('/') {
        return Err(StoreError::Store(format!(
            "nix daemon server store_dir must be an absolute path, got {:?}",
            config.store_dir
        )));
    }
    if !config.socket_path.is_absolute() {
        return Err(StoreError::Store(format!(
            "nix daemon socket path must be absolute, got '{}'",
            config.socket_path.display()
        )));
    }
    prepare_socket_path(&config.socket_path)?;
    let listener = UnixListener::bind(&config.socket_path).map_err(|err| {
        StoreError::Store(format!("binding nix daemon socket '{}': {err}", config.socket_path.display()))
    })?;
    #[cfg(unix)]
    {
        std::fs::set_permissions(&config.socket_path, std::fs::Permissions::from_mode(security.socket_mode)).map_err(
            |err| {
                StoreError::Store(format!(
                    "setting permissions {:o} on nix daemon socket '{}': {err}",
                    security.socket_mode,
                    config.socket_path.display()
                ))
            },
        )?;
    }

    let allowed_uids = Arc::new(resolve_daemon_allowed_uids(security.allowed_uids.as_deref()));
    let trusted_uids = if config.trusted {
        resolve_daemon_allowed_uids(security.trusted_uids.as_deref())
    } else {
        BTreeSet::new()
    };
    let mut trusted_verifying_keys = Vec::new();
    let mut seen_keys = BTreeSet::new();
    for raw in security.trusted_public_keys.iter().chain(config.trusted_public_keys.iter()) {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !seen_keys.insert(trimmed.to_string()) {
            continue;
        }
        let vk = VerifyingKey::parse(trimmed)
            .map_err(|err| StoreError::Store(format!("invalid trusted public key '{trimmed}': {err}")))?;
        trusted_verifying_keys.push(vk);
    }
    let conn_semaphore = Arc::new(Semaphore::new(security.max_connections.max(1)));

    let mut service = NixRemoteService::new(Arc::clone(&store), config.grpc_config());
    if let Some(hook) = &build_hook {
        service = service.with_build_hook(Arc::clone(hook));
    }
    let socket_path = config.socket_path.clone();
    let ctx = Arc::new(DaemonContext {
        store,
        service,
        config,
        build_hook,
        http: reqwest::Client::new(),
        next_assign_id: AtomicU64::new(1),
        handshake_timeout: security.handshake_timeout,
        trusted_uids,
        untrusted_option_policy: security.untrusted_option_policy,
        trusted_verifying_keys,
        max_referrers_scan: security.max_referrers_scan.max(1),
    });

    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            if !daemon_peer_uid_allowed(&stream, &allowed_uids) {
                                tracing::warn!("nix_daemon_server: rejected unauthorized SO_PEERCRED UID");
                                drop(stream);
                                continue;
                            }
                            let Ok(permit) = Arc::clone(&conn_semaphore).try_acquire_owned() else {
                                tracing::warn!("nix_daemon_server: max concurrent connection cap reached; rejecting client");
                                drop(stream);
                                continue;
                            };
                            let ctx = Arc::clone(&ctx);
                            connections.spawn(async move {
                                let _permit = permit;
                                if let Err(err) = ctx.serve_connection(stream).await {
                                    tracing::debug!("nix_daemon_server: connection closed with error: {err}");
                                }
                            });
                        }
                        Err(err) => {
                            tracing::warn!("nix_daemon_server: accept failed: {err}");
                            tokio::task::yield_now().await;
                        }
                    }
                }
            }
        }
    });

    Ok(NixDaemonServerHandle {
        socket_path,
        task: Some(task),
    })
}

// ── Wire helpers ─────────────────────────────────────────────────────────────

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u64(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
    let rem = bytes.len() % 8;
    if rem != 0 {
        out.extend_from_slice(&[0u8; 8][..8 - rem]);
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

fn put_strs<S: AsRef<str>>(out: &mut Vec<u8>, items: &[S]) {
    put_u64(out, items.len() as u64);
    for item in items {
        put_str(out, item.as_ref());
    }
}

async fn read_u64<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf).await?;
    Ok(u64::from_le_bytes(buf))
}

async fn read_bool<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<bool> {
    Ok(read_u64(r).await? != 0)
}

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

async fn read_bytes<R: AsyncRead + Unpin>(r: &mut R, max_len: u64) -> io::Result<Vec<u8>> {
    let len = read_u64(r).await?;
    if len > max_len {
        return Err(invalid_data(format!("wire string length {len} exceeds maximum {max_len}")));
    }
    let mut remaining = usize::try_from(len).map_err(|_| invalid_data("wire string length exceeds address space"))?;
    let mut buf = Vec::with_capacity(remaining.min(64 * 1024));
    let mut scratch = [0u8; 8192];
    while remaining > 0 {
        let to_read = remaining.min(scratch.len());
        r.read_exact(&mut scratch[..to_read]).await?;
        buf.extend_from_slice(&scratch[..to_read]);
        remaining -= to_read;
    }
    let rem = buf.len() % 8;
    if rem != 0 {
        let mut pad = [0u8; 8];
        r.read_exact(&mut pad[..8 - rem]).await?;
        if pad[..8 - rem].iter().any(|&b| b != 0) {
            return Err(invalid_data("non-zero padding in Nix wire string"));
        }
    }
    Ok(buf)
}

async fn read_string<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<String> {
    let bytes = read_bytes(r, MAX_WIRE_STRING_BYTES).await?;
    String::from_utf8(bytes).map_err(|err| invalid_data(format!("non-UTF-8 wire string: {err}")))
}

async fn read_count<R: AsyncRead + Unpin>(r: &mut R, what: &str) -> io::Result<usize> {
    let count = read_u64(r).await?;
    if count > MAX_WIRE_LIST_ITEMS {
        return Err(invalid_data(format!("{what} count {count} exceeds maximum {MAX_WIRE_LIST_ITEMS}")));
    }
    usize::try_from(count).map_err(|_| invalid_data(format!("{what} count exceeds address space")))
}

async fn read_strings<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Vec<String>> {
    let count = read_count(r, "wire string list").await?;
    let mut out = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        out.push(read_string(r).await?);
    }
    Ok(out)
}

/// Read a Nix `FramedSource` stream (`u64 len` + `len` raw bytes, terminated by a zero length).
async fn read_framed<R: AsyncRead + Unpin>(r: &mut R, max_total: u64) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut scratch = [0u8; 8192];
    loop {
        let len = read_u64(r).await?;
        if len == 0 {
            return Ok(out);
        }
        if (out.len() as u64).saturating_add(len) > max_total {
            return Err(invalid_data(format!("framed stream exceeds limit of {max_total} bytes")));
        }
        let mut remaining = usize::try_from(len).map_err(|_| invalid_data("frame length exceeds address space"))?;
        while remaining > 0 {
            let to_read = remaining.min(scratch.len());
            r.read_exact(&mut scratch[..to_read]).await?;
            out.extend_from_slice(&scratch[..to_read]);
            remaining -= to_read;
        }
    }
}

async fn read_unkeyed_valid_path_info<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<WireUnkeyedValidPathInfo> {
    let deriver = read_string(r).await?;
    let nar_hash_hex = read_string(r).await?;
    let references = read_strings(r).await?;
    let registration_time = read_u64(r).await?;
    let nar_size = read_u64(r).await?;
    let ultimate = read_bool(r).await?;
    let sigs = read_strings(r).await?;
    let ca = read_string(r).await?;
    Ok(WireUnkeyedValidPathInfo {
        deriver,
        nar_hash_hex,
        references,
        registration_time,
        nar_size,
        ultimate,
        sigs,
        ca,
    })
}

async fn read_basic_derivation<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<WireBasicDerivation> {
    let output_count = read_count(r, "BasicDerivation outputs").await?;
    let mut outputs = Vec::with_capacity(output_count.min(64));
    for _ in 0..output_count {
        outputs.push(WireBasicDerivationOutput {
            name: read_string(r).await?,
            path: read_string(r).await?,
            hash_algo: read_string(r).await?,
            hash: read_string(r).await?,
        });
    }
    let input_srcs = read_strings(r).await?;
    let platform = read_string(r).await?;
    let builder = read_string(r).await?;
    let args = read_strings(r).await?;
    let env_count = read_count(r, "BasicDerivation env").await?;
    let mut env = BTreeMap::new();
    for _ in 0..env_count {
        let key = read_string(r).await?;
        let value = read_string(r).await?;
        env.insert(key, value);
    }
    Ok(WireBasicDerivation {
        outputs,
        input_srcs,
        platform,
        builder,
        args,
        env,
    })
}

fn put_error(out: &mut Vec<u8>, version: u64, msg: &str) {
    put_u64(out, STDERR_ERROR);
    if proto_minor(version) >= 26 {
        put_str(out, "Error");
        put_u64(out, 0); // lvlError
        put_str(out, "Error");
        put_str(out, msg);
        put_u64(out, 0); // no position
        put_u64(out, 0); // no traces
    } else {
        put_str(out, msg);
        put_u64(out, 1);
    }
}

fn put_opt_u64(out: &mut Vec<u8>, value: Option<u64>) {
    match value {
        Some(v) => {
            put_u64(out, 1);
            put_u64(out, v);
        }
        None => put_u64(out, 0),
    }
}

/// Encode a `BuildResult` honoring the negotiated protocol version.
fn put_build_result(out: &mut Vec<u8>, version: u64, result: &WireBuildResult) {
    let minor = proto_minor(version);
    put_u64(out, result.status);
    put_str(out, &result.error_msg);
    if minor >= 29 {
        put_u64(out, result.times_built);
        put_u64(out, u64::from(result.is_non_deterministic));
        put_u64(out, result.start_time);
        put_u64(out, result.stop_time);
    }
    if minor >= 37 {
        put_opt_u64(out, result.cpu_user_us);
        put_opt_u64(out, result.cpu_system_us);
    }
    if minor >= 28 {
        put_u64(out, result.built_outputs.len() as u64);
        for (out_name, out_path) in &result.built_outputs {
            let id = format!("{PLACEHOLDER_DRV_HASH}!{out_name}");
            // Nix `Realisation::toJSON()` stores the store path base name in `outPath`.
            let out_base = out_path.rsplit('/').next().unwrap_or(out_path);
            let json = serde_json::json!({
                "id": id,
                "outPath": out_base,
                "signatures": [],
                "dependentRealisations": {},
            })
            .to_string();
            put_str(out, &id);
            put_str(out, &json);
        }
    }
}

// ── Errors ───────────────────────────────────────────────────────────────────

/// Per-opcode failure classification.
#[derive(Debug)]
enum DaemonError {
    /// Transport failure: the connection is dropped without a reply.
    Io(io::Error),
    /// Request fully consumed; reply with `STDERR_ERROR` and keep serving the connection.
    Op(String),
    /// Request framing unknown; reply with `STDERR_ERROR` and close the connection.
    Fatal(String),
}

impl From<io::Error> for DaemonError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<Status> for DaemonError {
    fn from(status: Status) -> Self {
        Self::Op(status.message().to_string())
    }
}

type OpResult = Result<(), DaemonError>;

// ── Server context ───────────────────────────────────────────────────────────

struct DaemonContext {
    store: Arc<StoreHandle>,
    service: NixRemoteService,
    config: NixDaemonServerConfig,
    build_hook: Option<Arc<dyn BuildDerivationHook>>,
    http: reqwest::Client,
    next_assign_id: AtomicU64,
    handshake_timeout: Duration,
    trusted_uids: BTreeSet<u32>,
    untrusted_option_policy: UntrustedOptionPolicy,
    trusted_verifying_keys: Vec<VerifyingKey>,
    max_referrers_scan: usize,
}

/// Per-connection negotiated state.
struct ConnState {
    version: u64,
    trusted_client: bool,
    max_silent_time: u64,
    build_timeout: u64,
    overrides: BTreeMap<String, String>,
}

struct SubstitutableInfo {
    deriver: String,
    references: Vec<String>,
    download_size: u64,
    nar_size: u64,
}

impl DaemonContext {
    fn store_dir(&self) -> &str {
        self.config.store_dir.trim_end_matches('/')
    }

    fn full_path(&self, base: &str) -> String {
        format!("{}/{base}", self.store_dir())
    }

    fn parse_store_path(&self, raw: &str) -> Result<StorePath<String>, DaemonError> {
        let store_dir = self.store_dir();
        let trimmed = raw.trim();
        let base = match trimmed.strip_prefix(store_dir).and_then(|rest| rest.strip_prefix('/')) {
            Some(rest) => rest,
            None if trimmed.starts_with('/') => {
                return Err(DaemonError::Op(format!("path '{trimmed}' is not in the Nix store '{store_dir}'")));
            }
            None => trimmed,
        };
        if base.is_empty() || base.contains('/') || base.contains('\0') {
            return Err(DaemonError::Op(format!("invalid store path '{raw}'")));
        }
        StorePath::from_bytes(base.as_bytes())
            .map_err(|err| DaemonError::Op(format!("invalid store path '{raw}': {err}")))
    }

    async fn serve_connection(&self, stream: UnixStream) -> io::Result<()> {
        let trusted_client = daemon_peer_uid_allowed(&stream, &self.trusted_uids);
        let (read_half, write_half) = stream.into_split();
        let mut r = BufReader::new(read_half);
        let mut w = BufWriter::new(write_half);
        let version = tokio::time::timeout(self.handshake_timeout, self.handshake(&mut r, &mut w, trusted_client))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "nix daemon handshake timed out"))??;
        let mut state = ConnState {
            version,
            trusted_client,
            max_silent_time: 0,
            build_timeout: 0,
            overrides: BTreeMap::new(),
        };
        loop {
            let op = match read_u64(&mut r).await {
                Ok(op) => op,
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(err) => return Err(err),
            };
            match self.dispatch(op, &mut state, &mut r, &mut w).await {
                Ok(()) => {}
                Err(DaemonError::Io(err)) => return Err(err),
                Err(DaemonError::Op(msg)) => {
                    tracing::debug!("nix_daemon_server: opcode {op} failed: {msg}");
                    let mut out = Vec::new();
                    put_error(&mut out, state.version, &msg);
                    w.write_all(&out).await?;
                    w.flush().await?;
                }
                Err(DaemonError::Fatal(msg)) => {
                    tracing::debug!("nix_daemon_server: fatal error on opcode {op}: {msg}");
                    let mut out = Vec::new();
                    put_error(&mut out, state.version, &msg);
                    w.write_all(&out).await?;
                    w.flush().await?;
                    return Ok(());
                }
            }
        }
    }

    async fn handshake<R, W>(&self, r: &mut R, w: &mut W, trusted_client: bool) -> io::Result<u64>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let magic = read_u64(r).await?;
        if magic != WORKER_MAGIC_1 {
            return Err(invalid_data(format!("protocol mismatch: bad client magic {magic:#x}")));
        }
        let mut out = Vec::with_capacity(16);
        put_u64(&mut out, WORKER_MAGIC_2);
        put_u64(&mut out, SERVER_PROTOCOL_VERSION);
        w.write_all(&out).await?;
        w.flush().await?;

        let client_version = read_u64(r).await?;
        if client_version >> 8 != 1 || proto_minor(client_version) < MIN_CLIENT_PROTOCOL_MINOR {
            return Err(invalid_data(format!(
                "unsupported client protocol version {}.{} (need >= 1.{MIN_CLIENT_PROTOCOL_MINOR})",
                client_version >> 8,
                proto_minor(client_version)
            )));
        }
        let negotiated = client_version.min(SERVER_PROTOCOL_VERSION);
        let minor = proto_minor(negotiated);
        if minor >= 14 && read_bool(r).await? {
            let _cpu_affinity = read_u64(r).await?;
        }
        if minor >= 11 {
            let _reserve_space = read_bool(r).await?;
        }
        out.clear();
        if minor >= 33 {
            put_str(&mut out, DAEMON_VERSION);
        }
        if minor >= 35 {
            put_u64(&mut out, if trusted_client { 1 } else { 2 });
        }
        put_u64(&mut out, STDERR_LAST);
        w.write_all(&out).await?;
        w.flush().await?;
        Ok(negotiated)
    }

    async fn dispatch<R, W>(&self, op: u64, state: &mut ConnState, r: &mut R, w: &mut W) -> OpResult
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut out = Vec::new();
        match op {
            opcode::IS_VALID_PATH => {
                let path = read_string(r).await?;
                let valid = !self.query_valid(vec![path], false).await?.is_empty();
                put_u64(&mut out, STDERR_LAST);
                put_u64(&mut out, u64::from(valid));
            }
            opcode::QUERY_REFERRERS => {
                let path = read_string(r).await?;
                let referrers = self.query_referrers(&path).await?;
                put_u64(&mut out, STDERR_LAST);
                put_strs(&mut out, &referrers);
            }
            opcode::BUILD_PATHS => {
                let paths = read_strings(r).await?;
                let build_mode = if proto_minor(state.version) >= 15 {
                    read_u64(r).await?
                } else {
                    0
                };
                self.build_paths(state, paths, build_mode, w).await?;
                return Ok(());
            }
            opcode::ENSURE_PATH => {
                let path = read_string(r).await?;
                if self.query_valid(vec![path.clone()], true).await?.is_empty() {
                    return Err(DaemonError::Op(format!("path '{path}' is not valid and could not be substituted")));
                }
                put_u64(&mut out, STDERR_LAST);
                put_u64(&mut out, 1);
            }
            opcode::ADD_TEMP_ROOT => {
                let path = read_string(r).await?;
                self.parse_store_path(&path)?;
                put_u64(&mut out, STDERR_LAST);
                put_u64(&mut out, 1);
            }
            opcode::ADD_INDIRECT_ROOT => {
                let path = read_string(r).await?;
                self.add_indirect_root(&path).await?;
                put_u64(&mut out, STDERR_LAST);
                put_u64(&mut out, 1);
            }
            opcode::FIND_ROOTS => {
                let roots = self.find_roots().await?;
                put_u64(&mut out, STDERR_LAST);
                put_u64(&mut out, roots.len() as u64);
                for (link, target) in &roots {
                    put_str(&mut out, link);
                    put_str(&mut out, target);
                }
            }
            opcode::SET_OPTIONS => {
                let warnings = self.read_set_options(state, r).await?;
                for warning in warnings {
                    put_u64(&mut out, STDERR_NEXT);
                    put_str(&mut out, &warning);
                }
                put_u64(&mut out, STDERR_LAST);
            }
            opcode::QUERY_PATH_INFO => {
                let path = read_string(r).await?;
                let info = self.query_path_info_bytes(&path).await?;
                put_u64(&mut out, STDERR_LAST);
                match info {
                    Some(bytes) => {
                        put_u64(&mut out, 1);
                        out.extend_from_slice(&bytes);
                    }
                    None => put_u64(&mut out, 0),
                }
            }
            opcode::QUERY_PATH_FROM_HASH_PART => {
                let hash_part = read_string(r).await?;
                let found = self.query_path_from_hash_part(&hash_part).await?;
                put_u64(&mut out, STDERR_LAST);
                put_str(&mut out, &found);
            }
            opcode::QUERY_SUBSTITUTABLE_PATH_INFOS => {
                let paths = if proto_minor(state.version) >= 22 {
                    let count = read_count(r, "StorePathCAMap").await?;
                    let mut paths = Vec::with_capacity(count.min(1024));
                    for _ in 0..count {
                        let path = read_string(r).await?;
                        let _ca = read_string(r).await?;
                        paths.push(path);
                    }
                    paths
                } else {
                    read_strings(r).await?
                };
                let mut entries = Vec::new();
                for raw in &paths {
                    let sp = self.parse_store_path(raw)?;
                    if let Some(info) = self.probe_substituters(&sp).await {
                        entries.push((self.full_path(&sp.to_string()), info));
                    }
                }
                put_u64(&mut out, STDERR_LAST);
                put_u64(&mut out, entries.len() as u64);
                for (path, info) in &entries {
                    put_str(&mut out, path);
                    put_str(&mut out, &info.deriver);
                    put_strs(&mut out, &info.references);
                    put_u64(&mut out, info.download_size);
                    put_u64(&mut out, info.nar_size);
                }
            }
            opcode::QUERY_VALID_PATHS => {
                let paths = read_strings(r).await?;
                let substitute = if proto_minor(state.version) >= 27 {
                    read_bool(r).await?
                } else {
                    false
                };
                let valid = self.query_valid(paths, substitute).await?;
                put_u64(&mut out, STDERR_LAST);
                put_strs(&mut out, &valid);
            }
            opcode::QUERY_SUBSTITUTABLE_PATHS => {
                let paths = read_strings(r).await?;
                let mut found = Vec::new();
                for raw in &paths {
                    let sp = self.parse_store_path(raw)?;
                    if self.probe_substituters(&sp).await.is_some() {
                        found.push(self.full_path(&sp.to_string()));
                    }
                }
                put_u64(&mut out, STDERR_LAST);
                put_strs(&mut out, &found);
            }
            opcode::QUERY_VALID_DERIVERS => {
                let path = read_string(r).await?;
                let derivers = self.query_valid_derivers(&path).await?;
                put_u64(&mut out, STDERR_LAST);
                put_strs(&mut out, &derivers);
            }
            opcode::BUILD_DERIVATION => {
                let drv_path = read_string(r).await?;
                let drv = read_basic_derivation(r).await?;
                let build_mode = read_u64(r).await?;
                self.build_derivation(state, &drv_path, drv, build_mode, w).await?;
                return Ok(());
            }
            opcode::NAR_FROM_PATH => {
                let path = read_string(r).await?;
                let nar = self.nar_from_path(&path).await?;
                put_u64(&mut out, STDERR_LAST);
                w.write_all(&out).await?;
                w.write_all(&nar).await?;
                w.flush().await?;
                return Ok(());
            }
            opcode::ADD_TO_STORE_NAR => {
                let path = read_string(r).await?;
                let info = read_unkeyed_valid_path_info(r).await?;
                let repair = read_bool(r).await?;
                let _dont_check_sigs = read_bool(r).await?;
                let nar = read_framed(r, MAX_FRAMED_BYTES).await?;
                self.ingest_wire_path(&WireValidPathInfo { path, info }, &nar, repair, state.trusted_client).await?;
                put_u64(&mut out, STDERR_LAST);
            }
            opcode::QUERY_MISSING => {
                let targets = read_strings(r).await?;
                let reply =
                    self.service.query_missing(Request::new(QueryMissingRequest { targets })).await?.into_inner();
                put_u64(&mut out, STDERR_LAST);
                put_strs(&mut out, &reply.will_build);
                put_strs(&mut out, &reply.will_substitute);
                put_strs(&mut out, &reply.unknown);
                put_u64(&mut out, reply.download_size);
                put_u64(&mut out, reply.nar_size);
            }
            opcode::QUERY_DERIVATION_OUTPUT_MAP => {
                let drv_path = read_string(r).await?;
                let outputs = self.query_derivation_output_map(&drv_path).await?;
                put_u64(&mut out, STDERR_LAST);
                put_u64(&mut out, outputs.len() as u64);
                for (name, path) in &outputs {
                    put_str(&mut out, name);
                    put_str(&mut out, path);
                }
            }
            opcode::ADD_MULTIPLE_TO_STORE => {
                let repair = read_bool(r).await?;
                let _dont_check_sigs = read_bool(r).await?;
                let payload = read_framed(r, MAX_FRAMED_BYTES).await?;
                self.add_multiple(&payload, repair, state.trusted_client).await?;
                put_u64(&mut out, STDERR_LAST);
            }
            opcode::BUILD_PATHS_WITH_RESULTS => {
                let paths = read_strings(r).await?;
                let build_mode = read_u64(r).await?;
                self.build_paths_with_results(state, paths, build_mode, w).await?;
                return Ok(());
            }
            opcode::ADD_PERM_ROOT => {
                let store_path = read_string(r).await?;
                let gc_root = read_string(r).await?;
                let link = self.add_perm_root(state, &store_path, &gc_root).await?;
                put_u64(&mut out, STDERR_LAST);
                put_str(&mut out, &link);
            }
            other => {
                return Err(DaemonError::Fatal(format!("invalid or unsupported worker operation {other}")));
            }
        }
        w.write_all(&out).await?;
        w.flush().await?;
        Ok(())
    }

    async fn read_set_options<R: AsyncRead + Unpin>(
        &self,
        state: &mut ConnState,
        r: &mut R,
    ) -> Result<Vec<String>, DaemonError> {
        let _keep_failed = read_bool(r).await?;
        let _keep_going = read_bool(r).await?;
        let _try_fallback = read_bool(r).await?;
        let _verbosity = read_u64(r).await?;
        let _max_build_jobs = read_u64(r).await?;
        let max_silent_time = read_u64(r).await?;
        let _use_build_hook = read_u64(r).await?;
        let _verbose_build = read_bool(r).await?;
        let _log_type = read_u64(r).await?;
        let _print_build_trace = read_u64(r).await?;
        let _build_cores = read_u64(r).await?;
        let _use_substitutes = read_bool(r).await?;
        // Consume every override pair before enforcing policy so a rejected SetOptions never
        // desynchronizes the connection framing.
        let mut parsed_overrides = Vec::new();
        if proto_minor(state.version) >= 12 {
            let count = read_count(r, "SetOptions overrides").await?;
            parsed_overrides.reserve(count.min(1024));
            for _ in 0..count {
                let name = read_string(r).await?;
                let value = read_string(r).await?;
                parsed_overrides.push((name, value));
            }
        }

        let mut disallowed_settings = Vec::new();
        let mut accepted = Vec::with_capacity(parsed_overrides.len());
        for (name, value) in parsed_overrides {
            if !state.trusted_client && !is_untrusted_allowed_setting(&name) {
                disallowed_settings.push(name);
            } else {
                accepted.push((name, value));
            }
        }

        let mut warnings = Vec::new();
        if !disallowed_settings.is_empty() {
            match self.untrusted_option_policy {
                UntrustedOptionPolicy::Reject => {
                    return Err(DaemonError::Op(format!(
                        "untrusted client is not allowed to override restricted setting(s): {}",
                        disallowed_settings.join(", ")
                    )));
                }
                UntrustedOptionPolicy::WarnAndIgnore => {
                    for name in disallowed_settings {
                        warnings
                            .push(format!("warning: ignoring untrusted override for restricted setting '{name}'\n"));
                    }
                }
            }
        }

        state.max_silent_time = max_silent_time;
        for (name, value) in accepted {
            let normalized = normalize_setting_name(&name);
            state.overrides.insert(normalized, value);
        }
        if let Some(timeout) = state
            .overrides
            .get("timeout")
            .or_else(|| state.overrides.get("build-timeout"))
            .and_then(|v| v.parse::<u64>().ok())
        {
            state.build_timeout = timeout;
        }
        if let Some(silent) = state
            .overrides
            .get("max-silent-time")
            .or_else(|| state.overrides.get("build-max-silent-time"))
            .and_then(|v| v.parse::<u64>().ok())
        {
            state.max_silent_time = silent;
        }
        Ok(warnings)
    }

    async fn query_referrers(&self, path: &str) -> Result<Vec<String>, DaemonError> {
        let target = self.parse_store_path(path)?;
        let cap = self.max_referrers_scan;
        let mut stream = self.store.pathinfo_service().list();
        let mut scanned = 0usize;
        let mut referrers = BTreeSet::new();
        while let Some(item) = stream.next().await {
            let pi = item.map_err(|err| DaemonError::Op(format!("scanning store for referrers of '{path}': {err}")))?;
            scanned += 1;
            if scanned > cap {
                return Err(DaemonError::Op(format!(
                    "QueryReferrers for '{path}' exceeded bounded scan limit of {cap} store paths"
                )));
            }
            if pi.references.iter().any(|reference| reference == &target) {
                referrers.insert(self.full_path(&pi.store_path.to_string()));
            }
        }
        Ok(referrers.into_iter().collect())
    }

    async fn query_valid_derivers(&self, path: &str) -> Result<Vec<String>, DaemonError> {
        let target = self.parse_store_path(path)?;
        let mut derivers = BTreeSet::new();
        if let Some(pi) = self
            .store
            .pathinfo_service()
            .get(*target.digest())
            .await
            .map_err(|err| DaemonError::Op(format!("pathinfo lookup failed for '{path}': {err}")))?
            && pi.store_path == target
            && let Some(drv) = pi.deriver
        {
            let drv_base = drv.to_string();
            let drv_full = if drv_base.ends_with(".drv") {
                self.full_path(&drv_base)
            } else {
                self.full_path(&format!("{drv_base}.drv"))
            };
            if !self.query_valid(vec![drv_full.clone()], false).await?.is_empty() {
                derivers.insert(drv_full);
            }
        }
        Ok(derivers.into_iter().collect())
    }

    async fn add_perm_root(
        &self,
        state: &ConnState,
        store_path_raw: &str,
        gc_root_raw: &str,
    ) -> Result<String, DaemonError> {
        if !state.trusted_client {
            return Err(DaemonError::Op("untrusted client is not privileged to create permanent GC roots".to_string()));
        }
        let sp = self.parse_store_path(store_path_raw)?;
        let full_store_path = self.full_path(&sp.to_string());

        if gc_root_raw.is_empty() || gc_root_raw.contains('\0') || gc_root_raw.chars().any(char::is_control) {
            return Err(DaemonError::Op(format!("invalid permanent GC root path '{gc_root_raw}'")));
        }
        if gc_root_raw.len() > MAX_PERM_ROOT_PATH_BYTES {
            return Err(DaemonError::Op(format!(
                "permanent GC root path exceeds maximum supported length of {MAX_PERM_ROOT_PATH_BYTES} bytes"
            )));
        }
        let gc_root_path = Path::new(gc_root_raw);
        if !gc_root_path.is_absolute() {
            return Err(DaemonError::Op(format!("permanent GC root path must be absolute: '{gc_root_raw}'")));
        }
        for component in gc_root_path.components() {
            if matches!(component, std::path::Component::ParentDir | std::path::Component::CurDir) {
                return Err(DaemonError::Op(format!(
                    "permanent GC root path must not contain '.' or '..': '{gc_root_raw}'"
                )));
            }
        }
        let store_dir = self.store_dir();
        if gc_root_raw == store_dir || gc_root_raw.starts_with(&format!("{store_dir}/")) {
            return Err(DaemonError::Op(format!(
                "permanent GC root path '{gc_root_raw}' must not point inside store directory '{store_dir}'"
            )));
        }
        let Some(parent) = gc_root_path.parent().map(Path::to_path_buf) else {
            return Err(DaemonError::Op(format!("permanent GC root path '{gc_root_raw}' has no parent directory")));
        };

        let reason = format!("{PERM_ROOT_REASON_PREFIX}{gc_root_raw}");
        let precheck_root = gc_root_path.to_path_buf();
        let precheck_parent = parent.clone();
        let precheck_store_dir = store_dir.to_string();
        let precheck_state_dir = self.store.state_dir().to_path_buf();
        let precheck_target = full_store_path.clone();
        let precheck_reason = reason.clone();

        let (already_pinned_same_path, stale_pinned_paths) = tokio::task::spawn_blocking(move || {
            if !precheck_parent.is_dir() {
                return Err(DaemonError::Op(format!(
                    "parent directory '{}' for permanent GC root does not exist",
                    precheck_parent.display()
                )));
            }
            if let Ok(canon_parent) = std::fs::canonicalize(&precheck_parent) {
                let canon_store =
                    std::fs::canonicalize(&precheck_store_dir).unwrap_or_else(|_| PathBuf::from(&precheck_store_dir));
                if canon_parent == canon_store || canon_parent.starts_with(&canon_store) {
                    return Err(DaemonError::Op(format!(
                        "permanent GC root parent '{}' resolves inside store directory '{}'",
                        precheck_parent.display(),
                        precheck_store_dir
                    )));
                }
            }
            match std::fs::symlink_metadata(&precheck_root) {
                Ok(meta) if !meta.file_type().is_symlink() => {
                    return Err(DaemonError::Op(format!(
                        "refusing to overwrite non-symlink permanent GC root path '{}'",
                        precheck_root.display()
                    )));
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(DaemonError::Op(format!(
                        "inspecting permanent GC root path '{}': {err}",
                        precheck_root.display()
                    )));
                }
            }
            let owner = crate::roots::operator_owner("nix-daemon")
                .map_err(|err| DaemonError::Op(format!("resolving daemon GC root owner: {err}")))?;
            let reports = crate::roots::list_interest_reports(&precheck_state_dir)
                .map_err(|err| DaemonError::Op(format!("inspecting existing GC roots: {err}")))?;
            let mut already_pinned = false;
            let mut stale_paths = Vec::new();
            for entry in reports {
                let matches_reason =
                    entry.interests.iter().any(|fact| fact.owner == owner && fact.reason == precheck_reason);
                if matches_reason {
                    if entry.logical_path == precheck_target {
                        already_pinned = true;
                    } else {
                        stale_paths.push(entry.logical_path);
                    }
                }
            }
            Ok((already_pinned, stale_paths))
        })
        .await
        .map_err(|err| DaemonError::Op(format!("permanent GC root pre-check task panicked: {err}")))??;

        // Persist the root registration before touching the filesystem so missing store paths
        // fail cleanly with zero side effects.
        self.store
            .pin_retained_root(&full_store_path, "nix-daemon", &reason)
            .await
            .map_err(|err| DaemonError::Op(format!("registering permanent GC root for '{full_store_path}': {err}")))?;

        let assign_id = self.next_assign_id.fetch_add(1, Ordering::Relaxed);
        let link_target = full_store_path.clone();
        let link_dest = gc_root_path.to_path_buf();
        let link_parent = parent;
        let install_res = tokio::task::spawn_blocking(move || -> Result<(), DaemonError> {
            #[cfg(unix)]
            {
                // Prefer atomic direct creation when the destination does not exist yet so a
                // concurrent non-symlink file cannot be overwritten.
                match std::os::unix::fs::symlink(&link_target, &link_dest) {
                    Ok(()) => return Ok(()),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => {
                        return Err(DaemonError::Op(format!(
                            "creating permanent GC root symlink '{}' -> '{link_target}': {err}",
                            link_dest.display()
                        )));
                    }
                }

                // Destination already exists: verify it is a symlink before atomically replacing it.
                match std::fs::symlink_metadata(&link_dest) {
                    Ok(meta) if !meta.file_type().is_symlink() => {
                        return Err(DaemonError::Op(format!(
                            "refusing to overwrite non-symlink permanent GC root path '{}'",
                            link_dest.display()
                        )));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(DaemonError::Op(format!(
                            "inspecting permanent GC root path '{}': {err}",
                            link_dest.display()
                        )));
                    }
                }

                let tmp_name = format!(".mantle-perm-root-{}-{assign_id}.tmp", std::process::id());
                let tmp_link = link_parent.join(tmp_name);
                std::os::unix::fs::symlink(&link_target, &tmp_link).map_err(|err| {
                    DaemonError::Op(format!(
                        "creating staging symlink '{}' -> '{link_target}': {err}",
                        tmp_link.display()
                    ))
                })?;
                // Re-verify immediately before rename to minimize any non-symlink overwrite race.
                match std::fs::symlink_metadata(&link_dest) {
                    Ok(meta) if !meta.file_type().is_symlink() => {
                        let _ = std::fs::remove_file(&tmp_link);
                        return Err(DaemonError::Op(format!(
                            "refusing to overwrite non-symlink permanent GC root path '{}'",
                            link_dest.display()
                        )));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        let _ = std::fs::remove_file(&tmp_link);
                        return Err(DaemonError::Op(format!(
                            "inspecting permanent GC root path '{}': {err}",
                            link_dest.display()
                        )));
                    }
                }
                if let Err(err) = std::fs::rename(&tmp_link, &link_dest) {
                    let _ = std::fs::remove_file(&tmp_link);
                    return Err(DaemonError::Op(format!(
                        "installing permanent GC root symlink '{}': {err}",
                        link_dest.display()
                    )));
                }
                Ok(())
            }
            #[cfg(not(unix))]
            {
                let _ = (assign_id, link_target, link_dest, link_parent);
                Err(DaemonError::Op("permanent GC root symlinks require Unix".to_string()))
            }
        })
        .await
        .map_err(|err| DaemonError::Op(format!("permanent GC root symlink task panicked: {err}")))?;

        if let Err(install_err) = install_res {
            if !already_pinned_same_path {
                let store = Arc::clone(&self.store);
                let rollback_path = full_store_path.clone();
                let rollback_reason = reason.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(err) = store.unpin_retained_root(&rollback_path, "nix-daemon", Some(&rollback_reason)) {
                        tracing::warn!(
                            "nix_daemon_server: failed to roll back perm root pin '{rollback_path}' ({rollback_reason}): {err}"
                        );
                    }
                })
                .await;
            }
            return Err(install_err);
        }

        if !stale_pinned_paths.is_empty() {
            let store = Arc::clone(&self.store);
            let cleanup_reason = reason;
            let _ = tokio::task::spawn_blocking(move || {
                for old_path in stale_pinned_paths {
                    if let Err(err) = store.unpin_retained_root(&old_path, "nix-daemon", Some(&cleanup_reason)) {
                        tracing::warn!(
                            "nix_daemon_server: failed to unpin superseded perm root '{old_path}' ({cleanup_reason}): {err}"
                        );
                    }
                }
            })
            .await;
        }

        Ok(gc_root_raw.to_string())
    }

    async fn add_indirect_root(&self, gc_root_raw: &str) -> OpResult {
        if gc_root_raw.is_empty() || gc_root_raw.contains('\0') || gc_root_raw.chars().any(char::is_control) {
            return Err(DaemonError::Op(format!("invalid indirect GC root path '{gc_root_raw}'")));
        }
        let gc_root_path = Path::new(gc_root_raw);
        if !gc_root_path.is_absolute() {
            return Err(DaemonError::Op(format!("indirect GC root path must be absolute: '{gc_root_raw}'")));
        }
        for component in gc_root_path.components() {
            if matches!(component, std::path::Component::ParentDir | std::path::Component::CurDir) {
                return Err(DaemonError::Op(format!(
                    "indirect GC root path must not contain '.' or '..': '{gc_root_raw}'"
                )));
            }
        }
        let store_dir = self.store_dir();
        if gc_root_raw == store_dir || gc_root_raw.starts_with(&format!("{store_dir}/")) {
            return Err(DaemonError::Op(format!(
                "indirect GC root path '{gc_root_raw}' must not point inside store directory '{store_dir}'"
            )));
        }
        if gc_root_raw.len() > MAX_PERM_ROOT_PATH_BYTES {
            return Ok(());
        }

        let probe_path = gc_root_path.to_path_buf();
        let target_raw = tokio::task::spawn_blocking(move || match std::fs::read_link(&probe_path) {
            Ok(target) => target.into_os_string().into_string().ok(),
            Err(_) => None,
        })
        .await
        .map_err(|err| DaemonError::Op(format!("indirect GC root read_link task panicked: {err}")))?;

        let Some(target_raw) = target_raw else {
            return Ok(());
        };
        let Ok(sp) = self.parse_store_path(&target_raw) else {
            return Ok(());
        };
        let Some(existing) = self.store.pathinfo_service().get(*sp.digest()).await.map_err(|err| {
            DaemonError::Op(format!("pathinfo lookup failed for indirect root '{target_raw}': {err}"))
        })?
        else {
            return Ok(());
        };
        if existing.store_path != sp {
            return Ok(());
        }

        let full_store_path = self.full_path(&sp.to_string());
        let reason = format!("{INDIRECT_ROOT_REASON_PREFIX}{gc_root_raw}");
        let state_dir = self.store.state_dir().to_path_buf();
        let check_target = full_store_path.clone();
        let check_reason = reason.clone();
        let stale_pinned_paths = tokio::task::spawn_blocking(move || -> Result<Vec<String>, DaemonError> {
            let owner = crate::roots::operator_owner("nix-daemon")
                .map_err(|err| DaemonError::Op(format!("resolving daemon GC root owner: {err}")))?;
            let reports = crate::roots::list_interest_reports(&state_dir)
                .map_err(|err| DaemonError::Op(format!("inspecting existing GC roots: {err}")))?;
            let mut stale = Vec::new();
            for entry in reports {
                let matches_reason =
                    entry.interests.iter().any(|fact| fact.owner == owner && fact.reason == check_reason);
                if matches_reason && entry.logical_path != check_target {
                    stale.push(entry.logical_path);
                }
            }
            Ok(stale)
        })
        .await
        .map_err(|err| DaemonError::Op(format!("indirect GC root pre-check task panicked: {err}")))??;

        self.store
            .pin_retained_root(&full_store_path, "nix-daemon", &reason)
            .await
            .map_err(|err| DaemonError::Op(format!("registering indirect GC root for '{full_store_path}': {err}")))?;

        if !stale_pinned_paths.is_empty() {
            let store = Arc::clone(&self.store);
            let cleanup_reason = reason;
            let _ = tokio::task::spawn_blocking(move || {
                for old_path in stale_pinned_paths {
                    if let Err(err) = store.unpin_retained_root(&old_path, "nix-daemon", Some(&cleanup_reason)) {
                        tracing::warn!(
                            "nix_daemon_server: failed to unpin superseded indirect root '{old_path}' ({cleanup_reason}): {err}"
                        );
                    }
                }
            })
            .await;
        }
        Ok(())
    }

    async fn find_roots(&self) -> Result<Vec<(String, String)>, DaemonError> {
        let state_dir = self.store.state_dir().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let reports = crate::roots::list_interest_reports(&state_dir)
                .map_err(|err| DaemonError::Op(format!("listing GC roots: {err}")))?;
            let mut roots = BTreeMap::new();
            for entry in reports {
                for fact in entry.interests {
                    if let Some(link) = fact
                        .reason
                        .strip_prefix(PERM_ROOT_REASON_PREFIX)
                        .or_else(|| fact.reason.strip_prefix(INDIRECT_ROOT_REASON_PREFIX))
                    {
                        if std::fs::read_link(link).ok().as_deref() == Some(Path::new(&entry.logical_path)) {
                            roots.insert(link.to_string(), entry.logical_path.clone());
                        }
                    } else {
                        let record_id = fact.record_id.as_deref().unwrap_or("legacy");
                        let synthetic = format!("{}/gc-roots/{}/{record_id}", state_dir.display(), fact.owner);
                        roots.insert(synthetic, entry.logical_path.clone());
                    }
                }
            }
            Ok(roots.into_iter().collect())
        })
        .await
        .map_err(|err| DaemonError::Op(format!("GC root enumeration task panicked: {err}")))?
    }

    /// Returns full store paths of the valid subset of `paths`, preserving request order.
    async fn query_valid(&self, paths: Vec<String>, substitute: bool) -> Result<Vec<String>, DaemonError> {
        for raw in &paths {
            self.parse_store_path(raw)?;
        }
        let reply = self
            .service
            .query_valid_paths(Request::new(QueryValidPathsRequest { paths, substitute }))
            .await?
            .into_inner();
        Ok(reply.paths.iter().map(|base| self.full_path(base)).collect())
    }

    async fn query_path_info_bytes(&self, path: &str) -> Result<Option<Vec<u8>>, DaemonError> {
        self.parse_store_path(path)?;
        let reply = self
            .service
            .query_path_infos(Request::new(QueryPathInfosRequest {
                paths: vec![path.to_string()],
            }))
            .await?
            .into_inner();
        Ok(reply.infos.into_iter().next().map(|pi| pi.info))
    }

    async fn query_path_from_hash_part(&self, hash_part: &str) -> Result<String, DaemonError> {
        if hash_part.len() != NIX_HASH_PART_LEN {
            return Ok(String::new());
        }
        let Ok(digest) = nixbase32::decode_fixed::<20>(hash_part) else {
            return Ok(String::new());
        };
        let found = self
            .store
            .pathinfo_service()
            .get(digest)
            .await
            .map_err(|err| DaemonError::Op(format!("pathinfo lookup failed for hash part {hash_part}: {err}")))?;
        if let Some(pi) = found {
            return Ok(self.full_path(&pi.store_path.to_string()));
        }
        if let Some(root) = &self.config.host_store_root {
            let prefix = format!("{hash_part}-");
            if let Ok(mut entries) = tokio::fs::read_dir(root).await {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else { continue };
                    if name.starts_with(&prefix) && StorePath::<String>::from_bytes(name.as_bytes()).is_ok() {
                        return Ok(self.full_path(name));
                    }
                }
            }
        }
        Ok(String::new())
    }

    async fn probe_substituters(&self, sp: &StorePath<String>) -> Option<SubstitutableInfo> {
        let store_dir = self.store_dir();
        let hash_b32 = nixbase32::encode(sp.digest());
        for raw_url in &self.config.substituters {
            let trimmed = raw_url.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            let text = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let url = format!("{trimmed}/{hash_b32}.narinfo");
                match self.http.get(&url).send().await {
                    Ok(resp) if resp.status().is_success() => resp.text().await.ok(),
                    _ => None,
                }
            } else {
                let dir = trimmed.strip_prefix("file://").unwrap_or(trimmed);
                tokio::fs::read_to_string(Path::new(dir).join(format!("{hash_b32}.narinfo"))).await.ok()
            };
            let Some(text) = text else { continue };
            let Ok(parsed) = NarInfo::parse_with_store_dir(&text, store_dir) else {
                continue;
            };
            if parsed.store_path.digest() != sp.digest() {
                continue;
            }
            let deriver = parsed
                .deriver
                .as_ref()
                .map(|drv| {
                    let base = drv.to_string();
                    if base.ends_with(".drv") {
                        self.full_path(&base)
                    } else {
                        self.full_path(&format!("{base}.drv"))
                    }
                })
                .unwrap_or_default();
            let references = parsed.references.iter().map(|r| self.full_path(&r.to_string())).collect();
            return Some(SubstitutableInfo {
                deriver,
                references,
                download_size: parsed.file_size.unwrap_or(parsed.nar_size),
                nar_size: parsed.nar_size,
            });
        }
        None
    }

    async fn nar_from_path(&self, path: &str) -> Result<Vec<u8>, DaemonError> {
        self.parse_store_path(path)?;
        let mut stream = self
            .service
            .fetch_nars(Request::new(FetchNarsRequest {
                paths: vec![path.to_string()],
            }))
            .await?
            .into_inner();
        let mut compressed = Vec::new();
        while let Some(frame) = stream.next().await {
            compressed.extend_from_slice(&frame?.data);
        }
        tokio::task::spawn_blocking(move || zstd::stream::decode_all(Cursor::new(compressed)))
            .await
            .map_err(|err| DaemonError::Op(format!("NAR decompression task panicked: {err}")))?
            .map_err(|err| DaemonError::Op(format!("decompressing NAR for '{path}': {err}")))
    }

    async fn build_derivation<W: AsyncWrite + Unpin>(
        &self,
        state: &ConnState,
        drv_path: &str,
        drv: WireBasicDerivation,
        build_mode: u64,
        w: &mut W,
    ) -> OpResult {
        if build_mode == BUILD_MODE_REPAIR && !state.trusted_client {
            return Err(DaemonError::Op("untrusted client is not allowed to use repair build mode".to_string()));
        }
        let sp = self.parse_store_path(drv_path)?;
        if !sp.name().ends_with(".drv") {
            return Err(DaemonError::Op(format!("derivation path '{drv_path}' must end with '.drv'")));
        }
        let Some(hook) = &self.build_hook else {
            return Err(DaemonError::Op("no BuildDerivationHook attached to Mantle nix daemon server".to_string()));
        };
        let mut drv_wire_bytes = Vec::new();
        encode_basic_derivation(&mut drv_wire_bytes, &drv)?;
        let request = BuildDerivationHookRequest {
            drv_path: sp.to_string(),
            drv_wire_bytes,
            parsed_drv: drv,
            build_mode: u32::try_from(build_mode)
                .map_err(|_| DaemonError::Op(format!("invalid build mode {build_mode}")))?,
            protocol: u32::try_from(state.version).unwrap_or(u32::MAX),
            assign_id: self.next_assign_id.fetch_add(1, Ordering::Relaxed),
            build_timeout: state.build_timeout,
            max_silent_time: state.max_silent_time,
        };
        let output = hook.build_derivation(request).await?;

        let mut out = Vec::new();
        for phase in &output.phases {
            put_u64(&mut out, STDERR_NEXT);
            put_str(&mut out, &format!("Running phase: {phase}\n"));
        }
        for line in &output.log_lines {
            let mut text = String::from_utf8_lossy(line).into_owned();
            if !text.ends_with('\n') {
                text.push('\n');
            }
            put_u64(&mut out, STDERR_NEXT);
            put_str(&mut out, &text);
        }
        put_u64(&mut out, STDERR_LAST);
        put_build_result(&mut out, state.version, &output.result);
        w.write_all(&out).await?;
        w.flush().await?;
        Ok(())
    }

    async fn load_derivation(&self, drv_sp: &StorePath<String>) -> Result<Derivation, DaemonError> {
        let bytes = if let Some(pi) = self
            .store
            .pathinfo_service()
            .get(*drv_sp.digest())
            .await
            .map_err(|err| DaemonError::Op(format!("pathinfo lookup failed for {drv_sp}: {err}")))?
        {
            let Node::File { digest, .. } = &pi.node else {
                return Err(DaemonError::Op(format!("derivation store path '{drv_sp}' is not a regular file")));
            };
            let Some(mut reader) = self
                .store
                .blob_service()
                .open_read(digest)
                .await
                .map_err(|err| DaemonError::Op(format!("reading derivation blob for {drv_sp}: {err}")))?
            else {
                return Err(DaemonError::Op(format!("derivation blob missing for '{drv_sp}'")));
            };
            let mut buf = Vec::new();
            reader
                .read_to_end(&mut buf)
                .await
                .map_err(|err| DaemonError::Op(format!("reading derivation bytes for {drv_sp}: {err}")))?;
            buf
        } else if let Some(root) = &self.config.host_store_root {
            let disk_path = root.join(drv_sp.to_string());
            tokio::fs::read(&disk_path).await.map_err(|err| {
                DaemonError::Op(format!("derivation '{drv_sp}' not found in store or host_store_root: {err}"))
            })?
        } else {
            return Err(DaemonError::Op(format!("derivation '{drv_sp}' is not present in store")));
        };

        Derivation::from_aterm_bytes(&bytes)
            .map_err(|err| DaemonError::Op(format!("parsing derivation ATerm '{drv_sp}': {err:?}")))
    }

    async fn query_derivation_output_map(&self, drv_path: &str) -> Result<Vec<(String, String)>, DaemonError> {
        let sp = self.parse_store_path(drv_path)?;
        let drv = self.load_derivation(&sp).await?;
        let store_dir = self.store_dir();
        Ok(drv
            .outputs
            .iter()
            .map(|(name, out)| (name.clone(), out.path_str_with_prefix(store_dir).into_owned()))
            .collect())
    }

    async fn execute_build_paths<W: AsyncWrite + Unpin + Send>(
        &self,
        state: &ConnState,
        paths: Vec<String>,
        build_mode: u64,
        w: &mut W,
    ) -> Result<Vec<(String, WireBuildResult)>, DaemonError> {
        if build_mode == BUILD_MODE_REPAIR && !state.trusted_client {
            return Err(DaemonError::Op("untrusted client is not allowed to use repair build mode".to_string()));
        }
        let mut built_drvs: BTreeMap<StorePath<String>, WireBuildResult> = BTreeMap::new();
        let mut results: Vec<(String, WireBuildResult)> = Vec::with_capacity(paths.len());

        for raw in paths {
            let (base_raw, has_bang) = match raw.rsplit_once('!') {
                Some((lhs, _rhs)) => (lhs, true),
                None => (raw.as_str(), false),
            };
            let sp = self.parse_store_path(base_raw)?;
            let res = if has_bang || sp.name().ends_with(".drv") {
                self.build_drv_closure(state, &sp, build_mode, &mut built_drvs, w).await?
            } else if !self.query_valid(vec![raw.clone()], true).await?.is_empty() {
                WireBuildResult {
                    status: 2, // AlreadyValid
                    ..WireBuildResult::default()
                }
            } else {
                WireBuildResult {
                    status: 4, // InputRejected
                    error_msg: format!("path '{raw}' is not valid"),
                    ..WireBuildResult::default()
                }
            };
            results.push((raw, res));
        }

        Ok(results)
    }

    async fn build_paths<W: AsyncWrite + Unpin + Send>(
        &self,
        state: &ConnState,
        paths: Vec<String>,
        build_mode: u64,
        w: &mut W,
    ) -> OpResult {
        let results = self.execute_build_paths(state, paths, build_mode, w).await?;
        for (path, res) in &results {
            if !matches!(res.status, 0 | 1 | 2 | 13) {
                let detail = if res.error_msg.is_empty() {
                    format!("build of '{path}' failed with status {}", res.status)
                } else {
                    format!("build of '{path}' failed (status {}): {}", res.status, res.error_msg)
                };
                return Err(DaemonError::Op(detail));
            }
        }
        let mut out = Vec::with_capacity(16);
        put_u64(&mut out, STDERR_LAST);
        put_u64(&mut out, 1);
        w.write_all(&out).await?;
        w.flush().await?;
        Ok(())
    }

    async fn build_paths_with_results<W: AsyncWrite + Unpin + Send>(
        &self,
        state: &ConnState,
        paths: Vec<String>,
        build_mode: u64,
        w: &mut W,
    ) -> OpResult {
        let results = self.execute_build_paths(state, paths, build_mode, w).await?;

        let mut out = Vec::new();
        put_u64(&mut out, STDERR_LAST);
        put_u64(&mut out, results.len() as u64);
        for (path, res) in &results {
            put_str(&mut out, path);
            put_build_result(&mut out, state.version, res);
        }
        w.write_all(&out).await?;
        w.flush().await?;
        Ok(())
    }

    async fn build_drv_closure<W: AsyncWrite + Unpin + Send>(
        &self,
        state: &ConnState,
        drv_sp: &StorePath<String>,
        build_mode: u64,
        built_drvs: &mut BTreeMap<StorePath<String>, WireBuildResult>,
        w: &mut W,
    ) -> Result<WireBuildResult, DaemonError> {
        if let Some(existing) = built_drvs.get(drv_sp) {
            return Ok(existing.clone());
        }
        if !drv_sp.name().ends_with(".drv") {
            return Err(DaemonError::Op(format!("derivation path '{drv_sp}' must end with '.drv'")));
        }
        let Some(hook) = &self.build_hook else {
            return Err(DaemonError::Op("no BuildDerivationHook attached to Mantle nix daemon server".to_string()));
        };

        let drv = self.load_derivation(drv_sp).await?;
        let store_dir = self.store_dir().to_string();

        // Recursively build input_derivations first and collect their output paths into input_srcs.
        let mut input_srcs: BTreeSet<String> = drv.input_sources.iter().map(|sp| format!("{store_dir}/{sp}")).collect();

        for (dep_sp, dep_out_names) in &drv.input_derivations {
            let dep_res = Box::pin(self.build_drv_closure(state, dep_sp, build_mode, built_drvs, w)).await?;
            if !matches!(dep_res.status, 0 | 1 | 2 | 13) {
                let fail = WireBuildResult {
                    status: 10, // DependencyFailed
                    error_msg: format!(
                        "dependency '{}' failed: {}",
                        self.full_path(&dep_sp.to_string()),
                        dep_res.error_msg
                    ),
                    ..WireBuildResult::default()
                };
                built_drvs.insert(drv_sp.clone(), fail.clone());
                return Ok(fail);
            }
            let dep_drv = self.load_derivation(dep_sp).await?;
            for out_name in dep_out_names {
                if let Some(out) = dep_drv.outputs.get(out_name) {
                    let abs = out.path_str_with_prefix(&store_dir);
                    if !abs.is_empty() {
                        input_srcs.insert(abs.into_owned());
                    }
                }
            }
        }

        let outputs = drv
            .outputs
            .iter()
            .map(|(name, out)| {
                let (hash_algo, hash) = match &out.ca_hash {
                    Some(CAHash::Flat(h)) => {
                        (h.algo().to_string(), data_encoding::HEXLOWER.encode(h.digest_as_bytes()))
                    }
                    Some(CAHash::Nar(h)) => {
                        (format!("r:{}", h.algo()), data_encoding::HEXLOWER.encode(h.digest_as_bytes()))
                    }
                    _ => (String::new(), String::new()),
                };
                WireBasicDerivationOutput {
                    name: name.clone(),
                    path: out.path_str_with_prefix(&store_dir).into_owned(),
                    hash_algo,
                    hash,
                }
            })
            .collect();

        let env = drv
            .environment
            .iter()
            .map(|(k, v)| (k.clone(), String::from_utf8_lossy(v.as_ref()).into_owned()))
            .collect();

        let basic_drv = WireBasicDerivation {
            outputs,
            input_srcs: input_srcs.into_iter().collect(),
            platform: drv.system.clone(),
            builder: drv.builder.clone(),
            args: drv.arguments.clone(),
            env,
        };

        let mut drv_wire_bytes = Vec::new();
        encode_basic_derivation(&mut drv_wire_bytes, &basic_drv)?;
        let request = BuildDerivationHookRequest {
            drv_path: drv_sp.to_string(),
            drv_wire_bytes,
            parsed_drv: basic_drv,
            build_mode: u32::try_from(build_mode)
                .map_err(|_| DaemonError::Op(format!("invalid build mode {build_mode}")))?,
            protocol: u32::try_from(state.version).unwrap_or(u32::MAX),
            assign_id: self.next_assign_id.fetch_add(1, Ordering::Relaxed),
            build_timeout: state.build_timeout,
            max_silent_time: state.max_silent_time,
        };
        let output = hook.build_derivation(request).await?;

        let mut stderr_buf = Vec::new();
        for phase in &output.phases {
            put_u64(&mut stderr_buf, STDERR_NEXT);
            put_str(&mut stderr_buf, &format!("Running phase: {phase}\n"));
        }
        for line in &output.log_lines {
            let mut text = String::from_utf8_lossy(line).into_owned();
            if !text.ends_with('\n') {
                text.push('\n');
            }
            put_u64(&mut stderr_buf, STDERR_NEXT);
            put_str(&mut stderr_buf, &text);
        }
        if !stderr_buf.is_empty() {
            w.write_all(&stderr_buf).await?;
            w.flush().await?;
        }

        built_drvs.insert(drv_sp.clone(), output.result.clone());
        Ok(output.result)
    }

    async fn add_multiple(&self, payload: &[u8], repair: bool, trusted_client: bool) -> OpResult {
        if repair && !trusted_client {
            return Err(DaemonError::Op(
                "untrusted client is not allowed to repair store paths via AddMultipleToStore".to_string(),
            ));
        }
        let mut cursor = Cursor::new(payload);
        let mut count_buf = [0u8; 8];
        std::io::Read::read_exact(&mut cursor, &mut count_buf)
            .map_err(|err| DaemonError::Op(format!("reading AddMultipleToStore count: {err}")))?;
        let count = u64::from_le_bytes(count_buf);
        if count > MAX_ADD_MULTIPLE_ENTRIES {
            return Err(DaemonError::Op(format!(
                "AddMultipleToStore entry count {count} exceeds limit {MAX_ADD_MULTIPLE_ENTRIES}"
            )));
        }
        for idx in 0..count {
            let vpi = decode_valid_path_info(&mut cursor)
                .map_err(|err| DaemonError::Op(format!("decoding ValidPathInfo at index {idx}: {err}")))?;
            let nar_len = usize::try_from(vpi.info.nar_size)
                .map_err(|_| DaemonError::Op(format!("nar_size overflow for {}", vpi.path)))?;
            let pos = usize::try_from(cursor.position()).unwrap_or(payload.len());
            let end = pos
                .checked_add(nar_len)
                .filter(|end| *end <= payload.len())
                .ok_or_else(|| DaemonError::Op(format!("truncated NAR payload for {}", vpi.path)))?;
            self.ingest_wire_path(&vpi, &payload[pos..end], repair, trusted_client).await?;
            cursor.set_position(end as u64);
        }
        Ok(())
    }

    fn has_valid_trusted_signature(
        &self,
        store_path: &StorePath<String>,
        nar_sha256: &[u8; 32],
        nar_size: u64,
        references: &[StorePath<String>],
        signatures: &[Signature<String>],
    ) -> bool {
        if signatures.is_empty() || self.trusted_verifying_keys.is_empty() {
            return false;
        }
        let mut sorted_refs: Vec<StorePathRef<'_>> = references.iter().map(StorePath::as_ref).collect();
        sorted_refs.sort_by_key(ToString::to_string);
        sorted_refs.dedup();
        let fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &store_path.as_ref(),
            nar_sha256,
            nar_size,
            sorted_refs.iter(),
            self.store_dir(),
        );
        signatures.iter().any(|sig| {
            let sig_ref = sig.as_ref();
            self.trusted_verifying_keys.iter().any(|vk| vk.verify(&fp, &sig_ref))
        })
    }

    async fn ingest_wire_path(
        &self,
        vpi: &WireValidPathInfo,
        nar: &[u8],
        repair: bool,
        trusted_client: bool,
    ) -> OpResult {
        let store_dir = self.store_dir().to_string();
        let store_path = self.parse_store_path(&vpi.path)?;
        if repair && !trusted_client {
            return Err(DaemonError::Op(format!(
                "untrusted client is not allowed to repair store path '{}'",
                vpi.path
            )));
        }

        let expected_sha256 = parse_nar_hash_sha256(&vpi.info.nar_hash_hex)
            .map_err(|err| DaemonError::Op(format!("invalid narHash for {store_path}: {err}")))?;
        if nar.len() as u64 != vpi.info.nar_size {
            return Err(DaemonError::Op(format!(
                "NAR size mismatch for {store_path}: declared {}, received {}",
                vpi.info.nar_size,
                nar.len()
            )));
        }
        let observed: [u8; 32] = Sha256::digest(nar).into();
        if observed != expected_sha256 {
            return Err(DaemonError::Op(format!(
                "NAR hash mismatch for {store_path}: expected {}, observed {}",
                data_encoding::HEXLOWER.encode(&expected_sha256),
                data_encoding::HEXLOWER.encode(&observed),
            )));
        }

        let ca = if vpi.info.ca.is_empty() {
            None
        } else {
            Some(
                CAHash::from_nix_hex_str(&vpi.info.ca)
                    .ok_or_else(|| DaemonError::Op(format!("invalid CA field '{}' for {store_path}", vpi.info.ca)))?,
            )
        };
        let mut references = Vec::with_capacity(vpi.info.references.len());
        for raw in &vpi.info.references {
            references.push(self.parse_store_path(raw)?);
        }
        let deriver = if vpi.info.deriver.is_empty() {
            None
        } else {
            let base = vpi
                .info
                .deriver
                .strip_prefix(store_dir.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .unwrap_or(&vpi.info.deriver);
            let normalized = base.strip_suffix(".drv").unwrap_or(base);
            Some(
                StorePath::from_bytes(normalized.as_bytes())
                    .map_err(|err| DaemonError::Op(format!("invalid deriver '{}': {err}", vpi.info.deriver)))?,
            )
        };
        let mut signatures = Vec::with_capacity(vpi.info.sigs.len());
        for raw in &vpi.info.sigs {
            signatures.push(
                Signature::<String>::parse(raw)
                    .map_err(|err| DaemonError::Op(format!("invalid signature '{raw}' for {store_path}: {err}")))?,
            );
        }

        if !trusted_client {
            let has_trusted_sig = self.has_valid_trusted_signature(
                &store_path,
                &expected_sha256,
                vpi.info.nar_size,
                &references,
                &signatures,
            );
            if !has_trusted_sig {
                if let Some(ca_hash) = &ca {
                    verify_untrusted_ca_content_and_path(
                        &store_path,
                        ca_hash,
                        &references,
                        nar,
                        &observed,
                        &store_dir,
                    )?;
                } else if signatures.is_empty() {
                    return Err(DaemonError::Op(format!(
                        "untrusted client cannot add unsigned input-addressed path '{}'",
                        vpi.path
                    )));
                } else {
                    return Err(DaemonError::Op(format!(
                        "untrusted client signature verification failed for '{}': no signature matches trusted public keys",
                        vpi.path
                    )));
                }
            }
        }

        if !repair
            && let Some(existing) = self
                .store
                .pathinfo_service()
                .get(*store_path.digest())
                .await
                .map_err(|err| DaemonError::Op(format!("pathinfo lookup failed for {store_path}: {err}")))?
            && existing.store_path == store_path
        {
            return Ok(());
        }

        let mut reader = Cursor::new(nar);
        let (node, ingested_sha256, ingested_size) =
            ingest_nar_and_hash(self.store.blob_service(), self.store.directory_service(), &mut reader, &ca)
                .await
                .map_err(|err| DaemonError::Op(format!("NAR ingestion failed for {store_path}: {err}")))?;
        if ingested_sha256 != expected_sha256 || ingested_size != vpi.info.nar_size {
            return Err(DaemonError::Op(format!("ingested NAR digest/size mismatch for {store_path}")));
        }

        self.store
            .pathinfo_service()
            .put(PathInfo {
                store_path: store_path.clone(),
                node: node.clone(),
                references,
                nar_size: ingested_size,
                nar_sha256: ingested_sha256,
                signatures,
                deriver,
                ca,
            })
            .await
            .map_err(|err| DaemonError::Op(format!("persisting PathInfo for {store_path}: {err}")))?;

        if let Some(host_root) = &self.config.host_store_root
            && crate::nix_grpc_server::dir_is_writable(host_root)
        {
            let dest = host_root.join(store_path.to_string());
            let exists = std::fs::symlink_metadata(&dest).is_ok();
            if repair && exists {
                let _ = remove_path_any(&dest);
            }
            if repair || !exists {
                let dest_str = dest.to_string_lossy().into_owned();
                let bs = self.store.blob_service();
                let ds = self.store.directory_service();
                export_castore_to_disk(&node, &dest_str, &bs, &ds).await.map_err(|err| {
                    DaemonError::Op(format!("materializing {store_path} into host_store_root: {err}"))
                })?;
            }
        }
        Ok(())
    }
}

fn verify_untrusted_ca_content_and_path(
    store_path: &StorePath<String>,
    ca: &CAHash,
    references: &[StorePath<String>],
    nar: &[u8],
    nar_sha256: &[u8; 32],
    store_dir: &str,
) -> Result<(), DaemonError> {
    let self_reference = references.iter().any(|r| r == store_path);
    if self_reference && !matches!(ca, CAHash::Nar(NixHash::Sha256(_))) {
        return Err(DaemonError::Op(format!(
            "untrusted content-addressed path '{store_path}' does not permit self-references for '{}'",
            ca.to_nix_nixbase32_string()
        )));
    }
    let mut other_refs: Vec<String> = references
        .iter()
        .filter(|r| *r != store_path)
        .map(|r| r.to_absolute_path_with_prefix(store_dir))
        .collect();
    other_refs.sort();
    other_refs.dedup();

    let mut nix_refs = other_refs.clone();
    if self_reference {
        nix_refs.push("self".to_string());
    }

    let compat_path_matches = nix_compat::store_path::build_ca_path_with_store_dir(
        store_path.name(),
        ca,
        other_refs.iter(),
        self_reference,
        store_dir,
    )
    .is_ok_and(|computed: StorePath<String>| computed == *store_path);
    let nix_path_matches = crate::ingest::derive_nix_ca_store_path(store_path.name(), ca, &nix_refs, store_dir)
        .is_ok_and(|computed| computed == *store_path);

    if !compat_path_matches && !nix_path_matches {
        return Err(DaemonError::Op(format!(
            "untrusted content-addressed store path mismatch for '{store_path}': requested store path does not match computed CA path"
        )));
    }

    match ca {
        CAHash::Nar(expected_hash) => {
            let observed = hash_bytes_with_algo(nar, expected_hash.algo(), Some(nar_sha256));
            if observed != *expected_hash {
                return Err(DaemonError::Op(format!(
                    "untrusted recursive CA hash mismatch for '{store_path}': expected {expected_hash}, observed {observed}"
                )));
            }
        }
        CAHash::Flat(expected_hash) => {
            let file_bytes = extract_single_regular_file_from_nar(nar, store_path, false)?;
            let observed = hash_bytes_with_algo(&file_bytes, expected_hash.algo(), None);
            if observed != *expected_hash {
                return Err(DaemonError::Op(format!(
                    "untrusted flat CA hash mismatch for '{store_path}': expected {expected_hash}, observed {observed}"
                )));
            }
        }
        CAHash::Text(expected_digest) => {
            let file_bytes = extract_single_regular_file_from_nar(nar, store_path, false)?;
            let sha256_digest: [u8; 32] = Sha256::digest(&file_bytes).into();
            let blake3_digest: [u8; 32] = *blake3::hash(&file_bytes).as_bytes();
            let valid_nix_text = nix_path_matches && sha256_digest == *expected_digest;
            let valid_compat_text = compat_path_matches && blake3_digest == *expected_digest;
            if !valid_nix_text && !valid_compat_text {
                return Err(DaemonError::Op(format!(
                    "untrusted text CA hash/path verification failed for '{store_path}'"
                )));
            }
        }
    }

    Ok(())
}

fn hash_bytes_with_algo(bytes: &[u8], algo: HashAlgo, precomputed_sha256: Option<&[u8; 32]>) -> NixHash {
    match algo {
        HashAlgo::Md5 => NixHash::Md5(md5::Md5::digest(bytes).into()),
        HashAlgo::Sha1 => NixHash::Sha1(sha1::Sha1::digest(bytes).into()),
        HashAlgo::Sha256 => {
            if let Some(digest) = precomputed_sha256 {
                NixHash::Sha256(*digest)
            } else {
                NixHash::Sha256(Sha256::digest(bytes).into())
            }
        }
        HashAlgo::Sha512 => NixHash::Sha512(Box::new(sha2::Sha512::digest(bytes).into())),
        HashAlgo::Blake3 => NixHash::Blake3(*blake3::hash(bytes).as_bytes()),
    }
}

fn extract_single_regular_file_from_nar(
    nar: &[u8],
    store_path: &StorePath<String>,
    allow_executable: bool,
) -> Result<Vec<u8>, DaemonError> {
    let mut cursor = Cursor::new(nar);
    let content = {
        let node = nix_compat::nar::reader::open(&mut cursor)
            .map_err(|err| DaemonError::Op(format!("parsing NAR for CA verification of '{store_path}': {err}")))?;
        match node {
            nix_compat::nar::reader::Node::File { executable, mut reader } => {
                if executable && !allow_executable {
                    return Err(DaemonError::Op(format!(
                        "content-addressed file '{store_path}' must not be executable"
                    )));
                }
                let mut content = Vec::with_capacity(usize::try_from(reader.len()).unwrap_or(0));
                std::io::Read::read_to_end(&mut reader, &mut content)
                    .map_err(|err| DaemonError::Op(format!("reading file from NAR for '{store_path}': {err}")))?;
                content
            }
            _ => {
                return Err(DaemonError::Op(format!(
                    "content-addressed path '{store_path}' requires a single regular file NAR"
                )));
            }
        }
    };
    if cursor.position() != nar.len() as u64 {
        return Err(DaemonError::Op(format!(
            "trailing bytes after NAR payload for content-addressed path '{store_path}'"
        )));
    }
    Ok(content)
}

fn parse_nar_hash_sha256(raw: &str) -> Result<[u8; 32], String> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let bytes = data_encoding::HEXLOWER_PERMISSIVE
            .decode(trimmed.as_bytes())
            .map_err(|err| format!("hex decode failed: {err}"))?;
        return bytes.try_into().map_err(|_| "expected 32-byte sha256 digest".to_string());
    }
    match NixHash::from_str(trimmed, Some(HashAlgo::Sha256)) {
        Ok(NixHash::Sha256(digest)) => Ok(digest),
        Ok(other) => Err(format!("expected sha256 nar hash, got {other}")),
        Err(err) => Err(format!("invalid sha256 nar hash '{trimmed}': {err}")),
    }
}

fn remove_path_any(path: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(path)?.file_type().is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use nix_compat::narinfo::SigningKey;
    use snix_castore::B3Digest;
    use snix_castore::Node;
    use tokio::net::unix::OwnedReadHalf;
    use tokio::net::unix::OwnedWriteHalf;

    use super::*;
    use crate::StoreBackend;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;
    use crate::nix_grpc_server::BuildDerivationHookOutput;
    use crate::nix_grpc_server::encode_valid_path_info;
    use crate::source_admission::TestSourceAdmission;

    const V137: u64 = (1 << 8) | 37;

    async fn open_test_store(dir: &Path) -> StoreHandle {
        let state_dir = dir.join("state");
        let output_dir = dir.join("output");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();
        StoreHandle::open(StoreConfig {
            backend: StoreBackend::Snix,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: Some(Arc::new(TestSourceAdmission)),
        })
        .await
        .unwrap()
    }

    fn make_store_path(name: &str, seed: u8) -> StorePath<String> {
        let mut digest = [seed; 20];
        for (idx, b) in name.as_bytes().iter().enumerate().take(20) {
            digest[idx] ^= *b;
        }
        StorePath::from_name_and_digest_fixed(name, digest).unwrap()
    }

    async fn ingest_blob(store: &StoreHandle, content: &[u8]) -> B3Digest {
        let mut writer = store.blob_service().open_write().await;
        writer.write_all(content).await.unwrap();
        writer.close().await.unwrap()
    }

    async fn put_file_path(
        store: &StoreHandle,
        name: &str,
        seed: u8,
        content: &[u8],
        references: Vec<StorePath<String>>,
        deriver: Option<StorePath<String>>,
    ) -> PathInfo {
        let digest = ingest_blob(store, content).await;
        let node = Node::File {
            digest,
            size: content.len() as u64,
            executable: false,
        };
        let mut nar = Vec::new();
        store.render_nar(&node, &mut nar).await.unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let signing_key = SigningKey::new("test-cache-1".to_string(), key);
        let mut pi = PathInfo {
            store_path: make_store_path(name, seed),
            node,
            references,
            nar_size: nar.len() as u64,
            nar_sha256: Sha256::digest(&nar).into(),
            signatures: Vec::new(),
            deriver,
            ca: None,
        };
        let mut narinfo = pi.to_narinfo();
        narinfo.add_signature_with_store_dir(&signing_key, store.store_dir());
        pi.signatures = narinfo.signatures.into_iter().map(|s| s.to_owned()).collect();
        store.pathinfo_service().put(pi.clone()).await.unwrap();
        pi
    }

    async fn render(store: &StoreHandle, pi: &PathInfo) -> Vec<u8> {
        let mut nar = Vec::new();
        store.render_nar(&pi.node, &mut nar).await.unwrap();
        nar
    }

    fn wire_info(pi: &PathInfo) -> WireUnkeyedValidPathInfo {
        WireUnkeyedValidPathInfo {
            deriver: pi.deriver.as_ref().map(|d| format!("/nix/store/{d}.drv")).unwrap_or_default(),
            nar_hash_hex: data_encoding::HEXLOWER.encode(&pi.nar_sha256),
            references: pi.references.iter().map(|r| format!("/nix/store/{r}")).collect(),
            registration_time: 0,
            nar_size: pi.nar_size,
            ultimate: false,
            sigs: pi.signatures.iter().map(ToString::to_string).collect(),
            ca: String::new(),
        }
    }

    fn full(sp: &StorePath<String>) -> String {
        format!("/nix/store/{sp}")
    }

    fn daemon_config(dir: &Path) -> NixDaemonServerConfig {
        NixDaemonServerConfig {
            socket_path: dir.join("daemon.sock"),
            ..NixDaemonServerConfig::default()
        }
    }

    /// Minimal Nix worker-protocol client used to drive the daemon over a real Unix socket.
    struct TestClient {
        r: BufReader<OwnedReadHalf>,
        w: OwnedWriteHalf,
        version: u64,
        daemon_version: Option<String>,
        trust: Option<u64>,
    }

    impl TestClient {
        async fn connect(path: &Path, version: u64) -> Self {
            let stream = UnixStream::connect(path).await.unwrap();
            let (rh, wh) = stream.into_split();
            let mut client = Self {
                r: BufReader::new(rh),
                w: wh,
                version,
                daemon_version: None,
                trust: None,
            };
            client.send_u64(WORKER_MAGIC_1).await;
            assert_eq!(client.u64().await, WORKER_MAGIC_2);
            let server_version = client.u64().await;
            assert_eq!(server_version, SERVER_PROTOCOL_VERSION);
            let negotiated = version.min(server_version);
            client.version = negotiated;
            let mut out = Vec::new();
            put_u64(&mut out, version);
            put_u64(&mut out, 0); // no CPU affinity
            put_u64(&mut out, 0); // reserveSpace = false
            client.send(&out).await;
            if proto_minor(negotiated) >= 33 {
                client.daemon_version = Some(client.string().await);
            }
            if proto_minor(negotiated) >= 35 {
                client.trust = Some(client.u64().await);
            }
            assert_eq!(client.u64().await, STDERR_LAST);
            client
        }

        async fn send(&mut self, bytes: &[u8]) {
            self.w.write_all(bytes).await.unwrap();
            self.w.flush().await.unwrap();
        }

        async fn send_u64(&mut self, v: u64) {
            self.send(&v.to_le_bytes()).await;
        }

        async fn u64(&mut self) -> u64 {
            read_u64(&mut self.r).await.unwrap()
        }

        async fn string(&mut self) -> String {
            read_string(&mut self.r).await.unwrap()
        }

        async fn strings(&mut self) -> Vec<String> {
            read_strings(&mut self.r).await.unwrap()
        }

        /// Drain stderr frames until `STDERR_LAST` (Ok(logs)) or `STDERR_ERROR` (Err(msg)).
        async fn stderr(&mut self) -> Result<Vec<String>, String> {
            let mut logs = Vec::new();
            loop {
                match self.u64().await {
                    STDERR_LAST => return Ok(logs),
                    STDERR_NEXT => logs.push(self.string().await),
                    STDERR_ERROR => {
                        assert_eq!(self.string().await, "Error");
                        let _level = self.u64().await;
                        let _name = self.string().await;
                        let msg = self.string().await;
                        assert_eq!(self.u64().await, 0);
                        assert_eq!(self.u64().await, 0);
                        return Err(msg);
                    }
                    other => panic!("unexpected stderr frame {other:#x}"),
                }
            }
        }

        async fn op_with_path(&mut self, op: u64, path: &str) -> Result<Vec<String>, String> {
            let mut out = Vec::new();
            put_u64(&mut out, op);
            put_str(&mut out, path);
            self.send(&out).await;
            self.stderr().await
        }

        async fn is_valid_path(&mut self, path: &str) -> bool {
            self.op_with_path(opcode::IS_VALID_PATH, path).await.unwrap();
            self.u64().await == 1
        }

        async fn set_options(&mut self, overrides: &[(&str, &str)]) {
            let mut out = Vec::new();
            put_u64(&mut out, opcode::SET_OPTIONS);
            for v in [0u64, 0, 0, 3, 4, 0, 0, 0, 0, 0, 8, 1] {
                put_u64(&mut out, v);
            }
            put_u64(&mut out, overrides.len() as u64);
            for (k, v) in overrides {
                put_str(&mut out, k);
                put_str(&mut out, v);
            }
            self.send(&out).await;
            assert_eq!(self.stderr().await, Ok(vec![]));
        }

        async fn query_valid_paths(&mut self, paths: &[String], substitute: bool) -> Vec<String> {
            let mut out = Vec::new();
            put_u64(&mut out, opcode::QUERY_VALID_PATHS);
            put_strs(&mut out, paths);
            put_u64(&mut out, u64::from(substitute));
            self.send(&out).await;
            self.stderr().await.unwrap();
            self.strings().await
        }

        async fn nar_from_path(&mut self, path: &str, nar_size: u64) -> Vec<u8> {
            self.op_with_path(opcode::NAR_FROM_PATH, path).await.unwrap();
            let mut nar = vec![0u8; usize::try_from(nar_size).unwrap()];
            self.r.read_exact(&mut nar).await.unwrap();
            nar
        }

        fn put_framed(out: &mut Vec<u8>, data: &[u8], chunk: usize) {
            for piece in data.chunks(chunk) {
                put_u64(out, piece.len() as u64);
                out.extend_from_slice(piece);
            }
            put_u64(out, 0);
        }
    }

    #[tokio::test]
    async fn handshake_set_options_is_valid_and_query_path_info_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;
        let dep = put_file_path(&store, "dep-1.0", 0x11, b"dep-body", vec![], None).await;
        let drv = make_store_path("app-1.0", 0x22);
        let app = put_file_path(&store, "app-1.0", 0x33, b"app-body", vec![dep.store_path.clone()], Some(drv)).await;
        let missing = make_store_path("missing-1.0", 0x44);

        let handle = start_nix_daemon_server(store, daemon_config(tmp.path()), None).await.unwrap();
        assert!(handle.unix_url().starts_with("unix:///"));
        assert!(handle.socket_path().exists());

        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        assert_eq!(client.version, V137);
        assert_eq!(client.daemon_version.as_deref(), Some(DAEMON_VERSION));
        assert_eq!(client.trust, Some(1));

        client.set_options(&[("timeout", "60"), ("max-silent-time", "30")]).await;
        assert!(client.is_valid_path(&full(&app.store_path)).await);
        assert!(client.is_valid_path(&full(&dep.store_path)).await);
        assert!(!client.is_valid_path(&full(&missing)).await);

        // QueryPathInfo hit: valid flag + exact UnkeyedValidPathInfo framing.
        client.op_with_path(opcode::QUERY_PATH_INFO, &full(&app.store_path)).await.unwrap();
        assert_eq!(client.u64().await, 1);
        let info = read_unkeyed_valid_path_info(&mut client.r).await.unwrap();
        assert_eq!(info.nar_hash_hex, data_encoding::HEXLOWER.encode(&app.nar_sha256));
        assert_eq!(info.nar_size, app.nar_size);
        assert_eq!(info.references, vec![full(&dep.store_path)]);
        assert!(info.deriver.ends_with("app-1.0.drv"), "deriver {}", info.deriver);
        assert_eq!(info.sigs.len(), 1);

        // QueryPathInfo miss.
        client.op_with_path(opcode::QUERY_PATH_INFO, &full(&missing)).await.unwrap();
        assert_eq!(client.u64().await, 0);

        // Path outside the store is a recoverable STDERR_ERROR; connection stays usable.
        let err = client.op_with_path(opcode::QUERY_PATH_INFO, "/tmp/not-a-store-path").await.unwrap_err();
        assert!(err.contains("not in the Nix store"), "{err}");
        assert!(client.is_valid_path(&full(&app.store_path)).await);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn query_path_from_hash_part_and_query_valid_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;
        let a = put_file_path(&store, "a-1.0", 0x51, b"a", vec![], None).await;
        let b = put_file_path(&store, "b-1.0", 0x52, b"b", vec![], None).await;
        let missing = make_store_path("missing-2.0", 0x53);

        let handle = start_nix_daemon_server(store, daemon_config(tmp.path()), None).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;

        let hash_part = nixbase32::encode(a.store_path.digest());
        client.op_with_path(opcode::QUERY_PATH_FROM_HASH_PART, &hash_part).await.unwrap();
        assert_eq!(client.string().await, full(&a.store_path));

        let missing_hash = nixbase32::encode(missing.digest());
        client.op_with_path(opcode::QUERY_PATH_FROM_HASH_PART, &missing_hash).await.unwrap();
        assert_eq!(client.string().await, "");

        let valid = client.query_valid_paths(&[full(&b.store_path), full(&missing), full(&a.store_path)], false).await;
        assert_eq!(valid, vec![full(&b.store_path), full(&a.store_path)]);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn nar_from_path_streams_exact_nar_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;
        let content = vec![0xABu8; 300_000];
        let pi = put_file_path(&store, "big-1.0", 0x61, &content, vec![], None).await;
        let expected = render(&store, &pi).await;

        let handle = start_nix_daemon_server(store, daemon_config(tmp.path()), None).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        let nar = client.nar_from_path(&full(&pi.store_path), pi.nar_size).await;
        assert_eq!(nar, expected);
        // Connection remains in sync after the raw NAR payload.
        assert!(client.is_valid_path(&full(&pi.store_path)).await);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn add_to_store_nar_upload_then_is_valid_and_nar_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let src = open_test_store(&tmp.path().join("src")).await;
        let dst = open_test_store(&tmp.path().join("dst")).await;
        let pi = put_file_path(&src, "upload-1.0", 0x71, b"uploaded-content\n", vec![], None).await;
        let nar = render(&src, &pi).await;

        let handle = start_nix_daemon_server(dst, daemon_config(tmp.path()), None).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        assert!(!client.is_valid_path(&full(&pi.store_path)).await);

        let mut out = Vec::new();
        put_u64(&mut out, opcode::ADD_TO_STORE_NAR);
        put_str(&mut out, &full(&pi.store_path));
        crate::nix_grpc_server::encode_unkeyed_valid_path_info(&mut out, &wire_info(&pi)).unwrap();
        put_u64(&mut out, 0); // repair
        put_u64(&mut out, 0); // dontCheckSigs
        TestClient::put_framed(&mut out, &nar, 7);
        client.send(&out).await;
        assert_eq!(client.stderr().await, Ok(vec![]));

        assert!(client.is_valid_path(&full(&pi.store_path)).await);
        assert_eq!(client.nar_from_path(&full(&pi.store_path), pi.nar_size).await, nar);

        // Tampered upload (wrong narHash) is rejected without desyncing the connection.
        let bad = put_file_path(&src, "bad-1.0", 0x72, b"bad-content", vec![], None).await;
        let bad_nar = render(&src, &bad).await;
        let mut bad_info = wire_info(&bad);
        bad_info.nar_hash_hex = "0".repeat(64);
        let mut out = Vec::new();
        put_u64(&mut out, opcode::ADD_TO_STORE_NAR);
        put_str(&mut out, &full(&bad.store_path));
        crate::nix_grpc_server::encode_unkeyed_valid_path_info(&mut out, &bad_info).unwrap();
        put_u64(&mut out, 0);
        put_u64(&mut out, 0);
        TestClient::put_framed(&mut out, &bad_nar, 4096);
        client.send(&out).await;
        let err = client.stderr().await.unwrap_err();
        assert!(err.contains("NAR hash mismatch"), "{err}");
        assert!(!client.is_valid_path(&full(&bad.store_path)).await);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn add_multiple_to_store_ingests_all_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let src = open_test_store(&tmp.path().join("src")).await;
        let dst = open_test_store(&tmp.path().join("dst")).await;
        let dep = put_file_path(&src, "mdep-1.0", 0x81, b"mdep", vec![], None).await;
        let app = put_file_path(&src, "mapp-1.0", 0x82, b"mapp", vec![dep.store_path.clone()], None).await;

        let mut payload = Vec::new();
        put_u64(&mut payload, 2);
        for pi in [&dep, &app] {
            encode_valid_path_info(&mut payload, &WireValidPathInfo {
                path: full(&pi.store_path),
                info: wire_info(pi),
            })
            .unwrap();
            payload.extend_from_slice(&render(&src, pi).await);
        }

        let handle = start_nix_daemon_server(dst, daemon_config(tmp.path()), None).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        let mut out = Vec::new();
        put_u64(&mut out, opcode::ADD_MULTIPLE_TO_STORE);
        put_u64(&mut out, 0);
        put_u64(&mut out, 0);
        TestClient::put_framed(&mut out, &payload, 100);
        client.send(&out).await;
        assert_eq!(client.stderr().await, Ok(vec![]));

        let valid = client.query_valid_paths(&[full(&dep.store_path), full(&app.store_path)], false).await;
        assert_eq!(valid, vec![full(&dep.store_path), full(&app.store_path)]);

        client.op_with_path(opcode::QUERY_PATH_INFO, &full(&app.store_path)).await.unwrap();
        assert_eq!(client.u64().await, 1);
        let info = read_unkeyed_valid_path_info(&mut client.r).await.unwrap();
        assert_eq!(info.references, vec![full(&dep.store_path)]);

        handle.shutdown().await.unwrap();
    }

    struct StubHook;

    #[async_trait::async_trait]
    impl BuildDerivationHook for StubHook {
        async fn build_derivation(
            &self,
            request: BuildDerivationHookRequest,
        ) -> Result<BuildDerivationHookOutput, Status> {
            assert_eq!(request.parsed_drv.builder, "/bin/sh");
            assert_eq!(request.max_silent_time, 30);
            assert_eq!(request.build_timeout, 60);
            assert_eq!(request.protocol, u32::try_from(V137).unwrap());
            let out_path = request.parsed_drv.outputs[0].path.clone();
            Ok(BuildDerivationHookOutput {
                phases: vec!["buildPhase".to_string()],
                log_lines: vec![b"hello from stub".to_vec()],
                result: WireBuildResult {
                    status: 0,
                    times_built: 1,
                    start_time: 10,
                    stop_time: 20,
                    cpu_user_us: Some(5),
                    built_outputs: BTreeMap::from([("out".to_string(), out_path)]),
                    ..WireBuildResult::default()
                },
                outputs: Vec::new(),
            })
        }
    }

    fn put_test_drv(out: &mut Vec<u8>, drv_path: &str, out_path: &str) {
        put_u64(out, opcode::BUILD_DERIVATION);
        put_str(out, drv_path);
        encode_basic_derivation(out, &WireBasicDerivation {
            outputs: vec![WireBasicDerivationOutput {
                name: "out".to_string(),
                path: out_path.to_string(),
                hash_algo: String::new(),
                hash: String::new(),
            }],
            input_srcs: vec![],
            platform: "x86_64-linux".to_string(),
            builder: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "echo hi > $out".to_string()],
            env: BTreeMap::from([("out".to_string(), out_path.to_string())]),
        })
        .unwrap();
        put_u64(out, 0); // bmNormal
    }

    #[tokio::test]
    async fn build_derivation_streams_logs_and_build_result_via_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;
        let drv = full(&make_store_path("hello-1.0.drv", 0x91));
        let out_path = full(&make_store_path("hello-1.0", 0x92));

        let hook: Arc<dyn BuildDerivationHook> = Arc::new(StubHook);
        let handle = start_nix_daemon_server(store, daemon_config(tmp.path()), Some(hook)).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        client.set_options(&[("timeout", "60"), ("max-silent-time", "30")]).await;

        let mut out = Vec::new();
        put_test_drv(&mut out, &drv, &out_path);
        client.send(&out).await;
        let logs = client.stderr().await.unwrap();
        assert_eq!(logs, vec![
            "Running phase: buildPhase\n".to_string(),
            "hello from stub\n".to_string()
        ]);

        // BuildResult @ 1.37
        assert_eq!(client.u64().await, 0); // status Built
        assert_eq!(client.string().await, "");
        assert_eq!(client.u64().await, 1); // timesBuilt
        assert_eq!(client.u64().await, 0); // isNonDeterministic
        assert_eq!(client.u64().await, 10);
        assert_eq!(client.u64().await, 20);
        assert_eq!(client.u64().await, 1);
        assert_eq!(client.u64().await, 5); // cpuUser
        assert_eq!(client.u64().await, 0); // cpuSystem absent
        assert_eq!(client.u64().await, 1);
        let id = client.string().await;
        assert!(id.ends_with("!out"), "{id}");
        let json: serde_json::Value = serde_json::from_str(&client.string().await).unwrap();
        let expected_base = out_path.rsplit('/').next().unwrap();
        assert_eq!(json["outPath"], expected_base);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn build_derivation_without_hook_returns_stderr_error() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;
        let handle = start_nix_daemon_server(store, daemon_config(tmp.path()), None).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        let mut out = Vec::new();
        put_test_drv(&mut out, &full(&make_store_path("x-1.0.drv", 0x93)), &full(&make_store_path("x-1.0", 0x94)));
        client.send(&out).await;
        let err = client.stderr().await.unwrap_err();
        assert!(err.contains("no BuildDerivationHook"), "{err}");
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn ensure_path_and_substitutable_queries_via_loopback_nix_cache_server() {
        let tmp = tempfile::tempdir().unwrap();
        let src = open_test_store(&tmp.path().join("src")).await;
        let dst = open_test_store(&tmp.path().join("dst")).await;
        let cached = put_file_path(&src, "cached-1.0", 0xA1, b"substitutable-content\n", vec![], None).await;
        let unknown = make_store_path("unknown-1.0", 0xA2);
        let expected_nar = render(&src, &cached).await;

        let cache_config = crate::nix_cache_server::NixCacheServerConfig::for_store(
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            &src,
        );
        let cache = crate::nix_cache_server::spawn_nix_cache_server(Arc::new(src), cache_config).await.unwrap();

        let verifying_key = nix_compat::narinfo::VerifyingKey::new(
            "test-cache-1".to_string(),
            ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]).verifying_key(),
        );
        let config = NixDaemonServerConfig {
            substituters: vec![cache.base_url()],
            trusted_public_keys: vec![verifying_key.to_string()],
            ..daemon_config(tmp.path())
        };
        let handle = start_nix_daemon_server(dst, config, None).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;

        // QuerySubstitutablePaths
        let mut out = Vec::new();
        put_u64(&mut out, opcode::QUERY_SUBSTITUTABLE_PATHS);
        put_strs(&mut out, &[full(&cached.store_path), full(&unknown)]);
        client.send(&out).await;
        client.stderr().await.unwrap();
        assert_eq!(client.strings().await, vec![full(&cached.store_path)]);

        // QuerySubstitutablePathInfos (StorePathCAMap at >= 1.22)
        let mut out = Vec::new();
        put_u64(&mut out, opcode::QUERY_SUBSTITUTABLE_PATH_INFOS);
        put_u64(&mut out, 2);
        for p in [full(&cached.store_path), full(&unknown)] {
            put_str(&mut out, &p);
            put_str(&mut out, "");
        }
        client.send(&out).await;
        client.stderr().await.unwrap();
        assert_eq!(client.u64().await, 1);
        assert_eq!(client.string().await, full(&cached.store_path));
        let _deriver = client.string().await;
        assert!(client.strings().await.is_empty());
        assert!(client.u64().await > 0);
        assert_eq!(client.u64().await, cached.nar_size);

        // QueryMissing
        let mut out = Vec::new();
        put_u64(&mut out, opcode::QUERY_MISSING);
        put_strs(&mut out, &[full(&cached.store_path), full(&unknown)]);
        client.send(&out).await;
        client.stderr().await.unwrap();
        assert!(client.strings().await.is_empty());
        assert_eq!(client.strings().await, vec![full(&cached.store_path)]);
        assert_eq!(client.strings().await, vec![full(&unknown)]);
        assert!(client.u64().await > 0);
        assert_eq!(client.u64().await, cached.nar_size);

        // EnsurePath pulls through the HTTP substituter.
        assert!(!client.is_valid_path(&full(&cached.store_path)).await);
        client.op_with_path(opcode::ENSURE_PATH, &full(&cached.store_path)).await.unwrap();
        assert_eq!(client.u64().await, 1);
        assert!(client.is_valid_path(&full(&cached.store_path)).await);
        assert_eq!(client.nar_from_path(&full(&cached.store_path), cached.nar_size).await, expected_nar);

        // EnsurePath on an unknown path fails cleanly.
        let err = client.op_with_path(opcode::ENSURE_PATH, &full(&unknown)).await.unwrap_err();
        assert!(err.contains("could not be substituted"), "{err}");

        handle.shutdown().await.unwrap();
        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unknown_opcode_returns_error_and_listener_keeps_serving() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;
        let pi = put_file_path(&store, "alive-1.0", 0xB1, b"alive", vec![], None).await;
        let handle = start_nix_daemon_server(store, daemon_config(tmp.path()), None).await.unwrap();

        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        client.send_u64(9999).await;
        let err = client.stderr().await.unwrap_err();
        assert!(err.contains("9999"), "{err}");
        // Server closes the desynced connection.
        let mut buf = [0u8; 1];
        assert_eq!(client.r.read(&mut buf).await.unwrap(), 0);

        let mut fresh = TestClient::connect(handle.socket_path(), V137).await;
        assert!(fresh.is_valid_path(&full(&pi.store_path)).await);

        // Bad magic is rejected without killing the listener.
        let mut bad = UnixStream::connect(handle.socket_path()).await.unwrap();
        bad.write_all(&0xdead_beef_u64.to_le_bytes()).await.unwrap();
        assert_eq!(bad.read(&mut buf).await.unwrap(), 0);

        let mut again = TestClient::connect(handle.socket_path(), V137).await;
        assert!(again.is_valid_path(&full(&pi.store_path)).await);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn older_protocol_negotiation_omits_version_and_trust_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;
        let pi = put_file_path(&store, "old-1.0", 0xC1, b"old", vec![], None).await;
        let config = NixDaemonServerConfig {
            trusted: false,
            ..daemon_config(tmp.path())
        };
        let handle = start_nix_daemon_server(store, config, None).await.unwrap();

        let mut c132 = TestClient::connect(handle.socket_path(), (1 << 8) | 32).await;
        assert_eq!(c132.version, (1 << 8) | 32);
        assert!(c132.daemon_version.is_none());
        assert!(c132.trust.is_none());
        assert!(c132.is_valid_path(&full(&pi.store_path)).await);

        let c135 = TestClient::connect(handle.socket_path(), (1 << 8) | 35).await;
        assert_eq!(c135.daemon_version.as_deref(), Some(DAEMON_VERSION));
        assert_eq!(c135.trust, Some(2));

        // Newer client (1.38) negotiates down to 1.37.
        let c138 = TestClient::connect(handle.socket_path(), (1 << 8) | 38).await;
        assert_eq!(c138.version, V137);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_removes_socket_and_stale_socket_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let config = daemon_config(tmp.path());
        let socket = config.socket_path.clone();
        // Stale socket left by a crashed daemon.
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        assert!(socket.exists());

        let store = open_test_store(&tmp.path().join("store")).await;
        let handle = start_nix_daemon_server(store, config, None).await.unwrap();
        assert_eq!(handle.unix_url(), format!("unix://{}", socket.display()));
        let _client = TestClient::connect(&socket, V137).await;
        handle.shutdown().await.unwrap();
        assert!(!socket.exists());

        // Regular files are never clobbered.
        std::fs::write(&socket, b"not a socket").unwrap();
        let store = open_test_store(&tmp.path().join("store2")).await;
        let err = start_nix_daemon_server(store, daemon_config(tmp.path()), None).await.err().unwrap();
        assert!(err.to_string().contains("not a socket"), "{err}");
    }

    #[tokio::test]
    async fn build_paths_with_results_and_query_derivation_output_map() {
        use nix_compat::derivation::Output;

        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;
        let dep_drv_sp = make_store_path("dep.drv", 0xa1);
        let dep_out_sp = make_store_path("dep", 0xa2);
        let root_drv_sp = make_store_path("root.drv", 0xa3);
        let root_out_sp = make_store_path("root", 0xa4);

        let dep_drv = Derivation {
            outputs: BTreeMap::from([("out".to_string(), Output {
                path: Some(dep_out_sp.clone()),
                ca_hash: None,
            })]),
            system: "x86_64-linux".to_string(),
            builder: "/bin/sh".to_string(),
            arguments: vec!["-c".to_string(), "echo dep > $out".to_string()],
            environment: BTreeMap::from([("out".to_string(), full(&dep_out_sp).into())]),
            ..Derivation::default()
        };
        let root_drv = Derivation {
            outputs: BTreeMap::from([("out".to_string(), Output {
                path: Some(root_out_sp.clone()),
                ca_hash: None,
            })]),
            input_derivations: BTreeMap::from([(dep_drv_sp.clone(), BTreeSet::from(["out".to_string()]))]),
            system: "x86_64-linux".to_string(),
            builder: "/bin/sh".to_string(),
            arguments: vec!["-c".to_string(), "echo root > $out".to_string()],
            environment: BTreeMap::from([("out".to_string(), full(&root_out_sp).into())]),
            ..Derivation::default()
        };

        let _ = put_file_path(&store, "dep.drv", 0xa1, &dep_drv.to_aterm_bytes(), vec![], None).await;
        let _ =
            put_file_path(&store, "root.drv", 0xa3, &root_drv.to_aterm_bytes(), vec![dep_drv_sp.clone()], None).await;

        let hook: Arc<dyn BuildDerivationHook> = Arc::new(StubHook);
        let handle = start_nix_daemon_server(store, daemon_config(tmp.path()), Some(hook)).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        client.set_options(&[("timeout", "60"), ("max-silent-time", "30")]).await;

        let derived_path = format!("{}!out", full(&root_drv_sp));
        let mut req = Vec::new();
        put_u64(&mut req, opcode::BUILD_PATHS_WITH_RESULTS);
        put_strs(&mut req, std::slice::from_ref(&derived_path));
        put_u64(&mut req, 0); // bmNormal
        client.send(&req).await;

        let logs = client.stderr().await.unwrap();
        assert!(logs.len() >= 4, "expected logs from both dep and root builds: {logs:?}");

        assert_eq!(client.u64().await, 1); // 1 KeyedBuildResult
        assert_eq!(client.string().await, derived_path);
        assert_eq!(client.u64().await, 0); // Built
        assert_eq!(client.string().await, "");
        assert_eq!(client.u64().await, 1); // timesBuilt
        assert_eq!(client.u64().await, 0); // isNonDeterministic
        assert_eq!(client.u64().await, 10);
        assert_eq!(client.u64().await, 20);
        assert_eq!(client.u64().await, 1);
        assert_eq!(client.u64().await, 5);
        assert_eq!(client.u64().await, 0);
        assert_eq!(client.u64().await, 1);
        let id = client.string().await;
        assert!(id.ends_with("!out"), "{id}");
        let json: serde_json::Value = serde_json::from_str(&client.string().await).unwrap();
        assert_eq!(json["outPath"], root_out_sp.to_string());

        // QueryDerivationOutputMap (op 41)
        client.op_with_path(opcode::QUERY_DERIVATION_OUTPUT_MAP, &full(&root_drv_sp)).await.unwrap();
        assert_eq!(client.u64().await, 1);
        assert_eq!(client.string().await, "out");
        assert_eq!(client.string().await, full(&root_out_sp));

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn nix_daemon_socket_enforces_0600_mode_peercred_uid_and_handshake_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;
        let handle = start_nix_daemon_server(store, daemon_config(tmp.path()), None).await.unwrap();

        #[cfg(unix)]
        {
            let mode = std::fs::metadata(handle.socket_path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "nix daemon socket must default to 0o600, got {:o}", mode);
        }
        handle.shutdown().await.unwrap();

        // Unauthorized peer UID is immediately disconnected.
        let store2 = Arc::new(open_test_store(&tmp.path().join("store2")).await);
        let denied_cfg = NixDaemonServerConfig {
            socket_path: tmp.path().join("denied-nix-daemon.sock"),
            ..NixDaemonServerConfig::default()
        };
        use std::os::unix::fs::MetadataExt;
        let my_uid = std::fs::metadata(tmp.path()).unwrap().uid();
        let denied_policy = NixDaemonSecurityPolicy {
            allowed_uids: Some(vec![my_uid.wrapping_add(10_000)]),
            handshake_timeout: Duration::from_millis(200),
            ..NixDaemonSecurityPolicy::default()
        };
        let denied_handle = start_nix_daemon_server_with_policy(store2, denied_cfg, None, denied_policy).await.unwrap();
        let mut s = UnixStream::connect(denied_handle.socket_path()).await.unwrap();
        let mut buf = [0u8; 8];
        let n = s.read(&mut buf).await.unwrap();
        assert_eq!(n, 0, "unauthorized peer UID must receive immediate EOF");
        denied_handle.shutdown().await.unwrap();

        // Stalled client that never completes handshake is closed after handshake_timeout.
        let store3 = Arc::new(open_test_store(&tmp.path().join("store3")).await);
        let timeout_cfg = NixDaemonServerConfig {
            socket_path: tmp.path().join("timeout-nix-daemon.sock"),
            ..NixDaemonServerConfig::default()
        };
        let timeout_policy = NixDaemonSecurityPolicy {
            handshake_timeout: Duration::from_millis(100),
            ..NixDaemonSecurityPolicy::default()
        };
        let timeout_handle =
            start_nix_daemon_server_with_policy(store3, timeout_cfg, None, timeout_policy).await.unwrap();
        let mut slow = UnixStream::connect(timeout_handle.socket_path()).await.unwrap();
        let mut buf2 = [0u8; 8];
        let n2 = tokio::time::timeout(Duration::from_secs(2), slow.read(&mut buf2))
            .await
            .expect("stalled handshake must time out")
            .unwrap();
        assert_eq!(n2, 0, "stalled handshake must close connection");
        timeout_handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn query_referrers_query_valid_derivers_add_perm_root_find_roots_and_build_paths() {
        use nix_compat::derivation::Output;

        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;

        // Seed a dependency, a valid .drv, and two dependents referencing dep.
        let dep = put_file_path(&store, "libdep-1.0", 0xd1, b"dep-bytes", vec![], None).await;
        let app_drv_sp = make_store_path("app-1.0.drv", 0xd2);
        let app_out_sp = make_store_path("app-1.0", 0xd3);
        let app_drv = Derivation {
            outputs: BTreeMap::from([("out".to_string(), Output {
                path: Some(app_out_sp.clone()),
                ca_hash: None,
            })]),
            system: "x86_64-linux".to_string(),
            builder: "/bin/sh".to_string(),
            arguments: vec!["-c".to_string(), "echo app > $out".to_string()],
            environment: BTreeMap::from([("out".to_string(), full(&app_out_sp).into())]),
            ..Derivation::default()
        };
        let _drv_pi = put_file_path(&store, "app-1.0.drv", 0xd2, &app_drv.to_aterm_bytes(), vec![], None).await;
        // Put output referencing `dep` and derived from `app-1.0.drv` (matching digest!).
        let app_pi = put_file_path(
            &store,
            "app-1.0",
            0xd3,
            b"app-bytes",
            vec![dep.store_path.clone()],
            Some(app_drv_sp.clone()),
        )
        .await;
        let tool_pi = put_file_path(&store, "tool-1.0", 0xd4, b"tool-bytes", vec![dep.store_path.clone()], None).await;
        // Missing deriver should NOT be returned by QueryValidDerivers.
        let orphan_drv = make_store_path("orphan-1.0.drv", 0xd5);
        let orphan_pi = put_file_path(&store, "orphan-1.0", 0xd6, b"orphan", vec![], Some(orphan_drv)).await;

        let hook: Arc<dyn BuildDerivationHook> = Arc::new(StubHook);
        let handle = start_nix_daemon_server(store, daemon_config(tmp.path()), Some(hook)).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        client.set_options(&[("timeout", "60"), ("max-silent-time", "30")]).await;

        // OP_QUERY_REFERRERS (6)
        client.op_with_path(opcode::QUERY_REFERRERS, &full(&dep.store_path)).await.unwrap();
        let mut expected_refs = vec![full(&app_pi.store_path), full(&tool_pi.store_path)];
        expected_refs.sort();
        assert_eq!(client.strings().await, expected_refs);

        client.op_with_path(opcode::QUERY_REFERRERS, &full(&app_pi.store_path)).await.unwrap();
        assert!(client.strings().await.is_empty());

        // OP_QUERY_VALID_DERIVERS (33)
        client.op_with_path(opcode::QUERY_VALID_DERIVERS, &full(&app_pi.store_path)).await.unwrap();
        assert_eq!(client.strings().await, vec![full(&app_drv_sp)]);

        client.op_with_path(opcode::QUERY_VALID_DERIVERS, &full(&orphan_pi.store_path)).await.unwrap();
        assert!(client.strings().await.is_empty());

        // OP_BUILD_PATHS (9)
        let derived = format!("{}!out", full(&app_drv_sp));
        let mut req = Vec::new();
        put_u64(&mut req, opcode::BUILD_PATHS);
        put_strs(&mut req, &[derived, full(&dep.store_path)]);
        put_u64(&mut req, 0); // bmNormal
        client.send(&req).await;
        let logs = client.stderr().await.unwrap();
        assert!(!logs.is_empty(), "expected streamed build logs from BuildPaths");
        assert_eq!(client.u64().await, 1);

        // OP_ADD_PERM_ROOT (47) + OP_FIND_ROOTS (14)
        let roots_dir = tmp.path().join("roots");
        std::fs::create_dir_all(&roots_dir).unwrap();
        let gc_root = roots_dir.join("app-result");
        let gc_root_str = gc_root.to_string_lossy().into_owned();
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_PERM_ROOT);
        put_str(&mut req, &full(&app_pi.store_path));
        put_str(&mut req, &gc_root_str);
        client.send(&req).await;
        client.stderr().await.unwrap();
        assert_eq!(client.string().await, gc_root_str);
        assert_eq!(std::fs::read_link(&gc_root).unwrap(), PathBuf::from(full(&app_pi.store_path)));

        // Reject traversal and non-symlink clobbering on AddPermRoot.
        let regular = roots_dir.join("not-a-symlink");
        std::fs::write(&regular, b"keep").unwrap();
        let mut bad_req = Vec::new();
        put_u64(&mut bad_req, opcode::ADD_PERM_ROOT);
        put_str(&mut bad_req, &full(&app_pi.store_path));
        put_str(&mut bad_req, &regular.to_string_lossy());
        client.send(&bad_req).await;
        let err = client.stderr().await.unwrap_err();
        assert!(err.contains("non-symlink"), "{err}");

        let mut traversal_req = Vec::new();
        put_u64(&mut traversal_req, opcode::ADD_PERM_ROOT);
        put_str(&mut traversal_req, &full(&app_pi.store_path));
        put_str(&mut traversal_req, &format!("{}/../escape", roots_dir.display()));
        client.send(&traversal_req).await;
        let err = client.stderr().await.unwrap_err();
        assert!(err.contains("'..'"), "{err}");

        // OP_FIND_ROOTS (14) returns the registered permanent root mapping.
        client.send_u64(opcode::FIND_ROOTS).await;
        client.stderr().await.unwrap();
        let count = client.u64().await;
        let mut found = BTreeMap::new();
        for _ in 0..count {
            let link = client.string().await;
            let target = client.string().await;
            found.insert(link, target);
        }
        assert_eq!(found.get(&gc_root_str).map(String::as_str), Some(full(&app_pi.store_path).as_str()));

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn untrusted_client_security_policy_enforces_set_options_repair_and_perm_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let src = open_test_store(&tmp.path().join("src")).await;
        let dst = Arc::new(open_test_store(&tmp.path().join("dst")).await);
        let pi = put_file_path(&src, "signed-1.0", 0xe1, b"signed-body", vec![], None).await;
        let nar = render(&src, &pi).await;

        // Untrusted via explicit empty `trusted_uids` even while `config.trusted == true`.
        let reject_policy = NixDaemonSecurityPolicy {
            trusted_uids: Some(vec![]),
            untrusted_option_policy: UntrustedOptionPolicy::Reject,
            ..NixDaemonSecurityPolicy::default()
        };
        let handle =
            start_nix_daemon_server_with_policy(Arc::clone(&dst), daemon_config(tmp.path()), None, reject_policy)
                .await
                .unwrap();

        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        assert_eq!(client.trust, Some(2), "empty trusted_uids must mark peer as untrusted");

        // Restricted setting override rejected with STDERR_ERROR and connection remains in sync.
        let mut req = Vec::new();
        put_u64(&mut req, opcode::SET_OPTIONS);
        for v in [0u64, 0, 0, 3, 4, 0, 0, 0, 0, 0, 8, 1] {
            put_u64(&mut req, v);
        }
        put_u64(&mut req, 2);
        put_str(&mut req, "timeout");
        put_str(&mut req, "45");
        put_str(&mut req, "substituters");
        put_str(&mut req, "https://evil.example/cache");
        client.send(&req).await;
        let err = client.stderr().await.unwrap_err();
        assert!(err.contains("substituters"), "{err}");

        // Safe setting still works on the same connection.
        client.set_options(&[("timeout", "45")]).await;

        // Untrusted AddToStoreNar with repair = true MUST be rejected (untrusted repair-flag privilege
        // escalation class).
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_TO_STORE_NAR);
        put_str(&mut req, &full(&pi.store_path));
        crate::nix_grpc_server::encode_unkeyed_valid_path_info(&mut req, &wire_info(&pi)).unwrap();
        put_u64(&mut req, 1); // repair = true
        put_u64(&mut req, 0);
        TestClient::put_framed(&mut req, &nar, 64);
        client.send(&req).await;
        let err = client.stderr().await.unwrap_err();
        assert!(err.contains("repair"), "{err}");

        // Untrusted AddMultipleToStore with repair = true MUST be rejected.
        let mut payload = Vec::new();
        put_u64(&mut payload, 0);
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_MULTIPLE_TO_STORE);
        put_u64(&mut req, 1); // repair = true
        put_u64(&mut req, 0);
        TestClient::put_framed(&mut req, &payload, 64);
        client.send(&req).await;
        let err = client.stderr().await.unwrap_err();
        assert!(err.contains("repair"), "{err}");

        // Untrusted AddPermRoot MUST be rejected.
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_PERM_ROOT);
        put_str(&mut req, &full(&pi.store_path));
        put_str(&mut req, &tmp.path().join("untrusted-root").to_string_lossy());
        client.send(&req).await;
        let err = client.stderr().await.unwrap_err();
        assert!(err.contains("not privileged"), "{err}");

        // Connection stays alive after all rejections.
        assert!(!client.is_valid_path(&full(&pi.store_path)).await);
        handle.shutdown().await.unwrap();

        // WarnAndIgnore policy ignores non-allowlisted settings and emits STDERR_NEXT warnings.
        let warn_cfg = NixDaemonServerConfig {
            socket_path: tmp.path().join("warn-daemon.sock"),
            trusted: false,
            ..NixDaemonServerConfig::default()
        };
        let warn_policy = NixDaemonSecurityPolicy {
            untrusted_option_policy: UntrustedOptionPolicy::WarnAndIgnore,
            ..NixDaemonSecurityPolicy::default()
        };
        let warn_handle = start_nix_daemon_server_with_policy(dst, warn_cfg, None, warn_policy).await.unwrap();
        let mut wclient = TestClient::connect(warn_handle.socket_path(), V137).await;
        let mut req = Vec::new();
        put_u64(&mut req, opcode::SET_OPTIONS);
        for v in [0u64, 0, 0, 3, 4, 0, 0, 0, 0, 0, 8, 1] {
            put_u64(&mut req, v);
        }
        put_u64(&mut req, 2);
        put_str(&mut req, "post-build-hook");
        put_str(&mut req, "/bin/pwn");
        put_str(&mut req, "extra-sandbox-paths");
        put_str(&mut req, "/etc/shadow");
        wclient.send(&req).await;
        let warnings = wclient.stderr().await.unwrap();
        assert_eq!(warnings.len(), 2, "expected 2 STDERR_NEXT warnings: {warnings:?}");
        assert!(warnings[0].contains("post-build-hook"));
        assert!(warnings[1].contains("extra-sandbox-paths"));
        warn_handle.shutdown().await.unwrap();
    }

    struct CaptureTimeoutHook {
        seen_timeout: Arc<AtomicU64>,
    }

    #[async_trait::async_trait]
    impl BuildDerivationHook for CaptureTimeoutHook {
        async fn build_derivation(
            &self,
            request: BuildDerivationHookRequest,
        ) -> Result<BuildDerivationHookOutput, Status> {
            self.seen_timeout.store(request.build_timeout, Ordering::SeqCst);
            let out_path = request.parsed_drv.outputs[0].path.clone();
            Ok(BuildDerivationHookOutput {
                phases: Vec::new(),
                log_lines: Vec::new(),
                result: WireBuildResult {
                    status: 0,
                    times_built: 1,
                    built_outputs: BTreeMap::from([("out".to_string(), out_path)]),
                    ..WireBuildResult::default()
                },
                outputs: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn nixos_set_options_succeeds_under_default_policy_preserves_timeout_and_drops_privileged_keys() {
        assert_eq!(NixDaemonSecurityPolicy::default().untrusted_option_policy, UntrustedOptionPolicy::WarnAndIgnore);

        // Allowlist normalization covers case & underscore aliases while blocking privileged keys.
        assert!(is_untrusted_allowed_setting("timeout"));
        assert!(is_untrusted_allowed_setting("TIMEOUT"));
        assert!(is_untrusted_allowed_setting("build_timeout"));
        assert!(is_untrusted_allowed_setting("max_silent_time"));
        assert!(is_untrusted_allowed_setting("keep_going"));
        assert!(is_untrusted_allowed_setting("print-build-logs"));
        for disallowed in [
            "substituters",
            "SUBSTITUTERS",
            "trusted-public-keys",
            "trusted_public_keys",
            "binary-caches",
            "binary_caches",
            "trusted-substituters",
            "sandbox",
            "sandbox-paths",
            "extra-sandbox-paths",
            "trusted-users",
            "require-sigs",
            "system-features",
            "unknown-arbitrary-option",
        ] {
            assert!(!is_untrusted_allowed_setting(disallowed), "{disallowed} must not be allowlisted");
            assert!(is_restricted_setting(disallowed), "{disallowed} must be restricted");
        }

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(open_test_store(&tmp.path().join("store")).await);
        let seen_timeout = Arc::new(AtomicU64::new(0));
        let hook: Arc<dyn BuildDerivationHook> = Arc::new(CaptureTimeoutHook {
            seen_timeout: Arc::clone(&seen_timeout),
        });

        // Default NixDaemonSecurityPolicy with untrusted client (trusted = false).
        let cfg = NixDaemonServerConfig {
            socket_path: tmp.path().join("nixos-default.sock"),
            trusted: false,
            ..NixDaemonServerConfig::default()
        };
        let handle = start_nix_daemon_server_with_arc(Arc::clone(&store), cfg.clone(), Some(hook)).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        assert_eq!(client.trust, Some(2));

        let nixos_overrides = [
            ("substituters", "https://cache.nixos.org https://evil.example"),
            ("trusted-public-keys", "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="),
            ("sandbox", "false"),
            ("system-features", "nixos-test benchmark big-parallel kvm"),
            ("require-sigs", "false"),
            ("trusted-users", "root attacker"),
            ("timeout", "42"),
        ];
        let mut req = Vec::new();
        put_u64(&mut req, opcode::SET_OPTIONS);
        for v in [0u64, 0, 0, 3, 4, 0, 0, 0, 0, 0, 8, 1] {
            put_u64(&mut req, v);
        }
        put_u64(&mut req, nixos_overrides.len() as u64);
        for (k, v) in &nixos_overrides {
            put_str(&mut req, k);
            put_str(&mut req, v);
        }
        client.send(&req).await;
        let warnings = client.stderr().await.unwrap();
        assert_eq!(warnings.len(), 6, "expected 6 warnings for 6 privileged keys: {warnings:?}");

        // Confirm `timeout=42` actually took effect via BuildDerivation.
        let mut drv_req = Vec::new();
        put_test_drv(
            &mut drv_req,
            &full(&make_store_path("nixos-opt-1.0.drv", 0xf1)),
            &full(&make_store_path("nixos-opt-1.0", 0xf2)),
        );
        client.send(&drv_req).await;
        client.stderr().await.unwrap();
        let _status = client.u64().await;
        assert_eq!(seen_timeout.load(Ordering::SeqCst), 42, "timeout=42 must be preserved");
        handle.shutdown().await.unwrap();

        // Directly verify internal `ConnState.overrides` contains ONLY `timeout=42` and drops all
        // privileged keys.
        let ctx = DaemonContext {
            store: Arc::clone(&store),
            service: NixRemoteService::new(Arc::clone(&store), cfg.grpc_config()),
            config: cfg,
            build_hook: None,
            http: reqwest::Client::new(),
            next_assign_id: AtomicU64::new(1),
            handshake_timeout: DEFAULT_DAEMON_HANDSHAKE_TIMEOUT,
            trusted_uids: BTreeSet::new(),
            untrusted_option_policy: NixDaemonSecurityPolicy::default().untrusted_option_policy,
            trusted_verifying_keys: Vec::new(),
            max_referrers_scan: DEFAULT_MAX_QUERY_REFERRERS_SCAN,
        };
        let mut wire = Vec::new();
        for v in [0u64, 0, 0, 3, 4, 0, 0, 0, 0, 0, 8, 1] {
            put_u64(&mut wire, v);
        }
        let extended_overrides = [
            ("substituters", "https://evil.example"),
            ("trusted-public-keys", "evil:AAAA"),
            ("binary-caches", "https://evil.example"),
            ("trusted-substituters", "https://evil.example"),
            ("sandbox", "false"),
            ("sandbox-paths", "/etc/shadow"),
            ("extra-sandbox-paths", "/root"),
            ("system-features", "kvm"),
            ("require-sigs", "false"),
            ("trusted-users", "attacker"),
            ("timeout", "42"),
        ];
        put_u64(&mut wire, extended_overrides.len() as u64);
        for (k, v) in &extended_overrides {
            put_str(&mut wire, k);
            put_str(&mut wire, v);
        }
        let mut state = ConnState {
            version: V137,
            trusted_client: false,
            max_silent_time: 0,
            build_timeout: 0,
            overrides: BTreeMap::new(),
        };
        let warnings = ctx.read_set_options(&mut state, &mut Cursor::new(wire)).await.unwrap();
        assert_eq!(warnings.len(), 10);
        assert_eq!(state.build_timeout, 42);
        assert_eq!(state.overrides.len(), 1, "privileged keys must never be stored: {:?}", state.overrides);
        assert_eq!(state.overrides.get("timeout").map(String::as_str), Some("42"));
    }

    async fn send_add_to_store_nar(
        client: &mut TestClient,
        store_path: &str,
        info: &WireUnkeyedValidPathInfo,
        repair: bool,
        nar: &[u8],
    ) -> Result<Vec<String>, String> {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_TO_STORE_NAR);
        put_str(&mut req, store_path);
        crate::nix_grpc_server::encode_unkeyed_valid_path_info(&mut req, info).unwrap();
        put_u64(&mut req, u64::from(repair));
        put_u64(&mut req, 0);
        TestClient::put_framed(&mut req, nar, 64);
        client.send(&req).await;
        client.stderr().await
    }

    #[tokio::test]
    async fn untrusted_ingest_enforces_ed25519_signatures_and_ca_path_verification() {
        let tmp = tempfile::tempdir().unwrap();
        let src = open_test_store(&tmp.path().join("src")).await;
        let dst = Arc::new(open_test_store(&tmp.path().join("dst")).await);

        let trusted_sk = ed25519_dalek::SigningKey::from_bytes(&[0x42u8; 32]);
        let trusted_signer = SigningKey::new("trusted-cache-1".to_string(), trusted_sk.clone());
        let trusted_vk = VerifyingKey::new("trusted-cache-1".to_string(), trusted_sk.verifying_key());
        let untrusted_sk = ed25519_dalek::SigningKey::from_bytes(&[0x99u8; 32]);
        let untrusted_signer = SigningKey::new("trusted-cache-1".to_string(), untrusted_sk);

        let cfg = NixDaemonServerConfig {
            socket_path: tmp.path().join("untrusted-ingest.sock"),
            trusted: false,
            ..NixDaemonServerConfig::default()
        };
        let policy = NixDaemonSecurityPolicy {
            trusted_public_keys: vec![trusted_vk.to_string()],
            ..NixDaemonSecurityPolicy::default()
        };
        let handle = start_nix_daemon_server_with_policy(Arc::clone(&dst), cfg, None, policy).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        assert_eq!(client.trust, Some(2));

        // 1. Forged malformed signature `x:AAAA` from untrusted client MUST be rejected.
        let pi_forged = put_file_path(&src, "forged-1.0", 0xa1, b"forged-payload", vec![], None).await;
        let nar_forged = render(&src, &pi_forged).await;
        let mut info_forged = wire_info(&pi_forged);
        info_forged.sigs = vec!["x:AAAA".to_string()];
        let err = send_add_to_store_nar(&mut client, &full(&pi_forged.store_path), &info_forged, false, &nar_forged)
            .await
            .unwrap_err();
        assert!(err.contains("signature"), "{err}");
        assert!(!client.is_valid_path(&full(&pi_forged.store_path)).await);

        // 2. Syntactically valid 64-byte Ed25519 signature signed by wrong key MUST be rejected.
        let mut bad_sig_narinfo = pi_forged.to_narinfo();
        bad_sig_narinfo.signatures.clear();
        bad_sig_narinfo.add_signature_with_store_dir(&untrusted_signer, "/nix/store");
        let mut info_wrong_key = wire_info(&pi_forged);
        info_wrong_key.sigs = bad_sig_narinfo.signatures.iter().map(ToString::to_string).collect();
        let err = send_add_to_store_nar(&mut client, &full(&pi_forged.store_path), &info_wrong_key, false, &nar_forged)
            .await
            .unwrap_err();
        assert!(err.contains("signature verification failed"), "{err}");
        assert!(!client.is_valid_path(&full(&pi_forged.store_path)).await);

        // 3. Real valid Ed25519 signature matching `trusted_public_keys` MUST be accepted.
        let pi_valid_sig = put_file_path(&src, "verified-sig-1.0", 0xa2, b"verified-sig-body", vec![], None).await;
        let nar_valid_sig = render(&src, &pi_valid_sig).await;
        let mut valid_narinfo = pi_valid_sig.to_narinfo();
        valid_narinfo.signatures.clear();
        valid_narinfo.add_signature_with_store_dir(&trusted_signer, "/nix/store");
        let mut info_valid_sig = wire_info(&pi_valid_sig);
        info_valid_sig.sigs = valid_narinfo.signatures.iter().map(ToString::to_string).collect();
        send_add_to_store_nar(&mut client, &full(&pi_valid_sig.store_path), &info_valid_sig, false, &nar_valid_sig)
            .await
            .unwrap();
        assert!(client.is_valid_path(&full(&pi_valid_sig.store_path)).await);
        assert_eq!(client.nar_from_path(&full(&pi_valid_sig.store_path), pi_valid_sig.nar_size).await, nar_valid_sig);

        // 4. `repair = true` from untrusted client MUST still be rejected even with a valid signature.
        let err =
            send_add_to_store_nar(&mut client, &full(&pi_valid_sig.store_path), &info_valid_sig, true, &nar_valid_sig)
                .await
                .unwrap_err();
        assert!(err.contains("repair"), "{err}");

        // 5. `fixed:` CA path-squatting attempt (wrong store path for the CA digest) MUST be rejected.
        let ca_content = b"fixed-output-payload\n";
        let ca_pi_src = put_file_path(&src, "ca-recursive-1.0", 0xa3, ca_content, vec![], None).await;
        let ca_nar = render(&src, &ca_pi_src).await;
        let ca_nar_sha256: [u8; 32] = Sha256::digest(&ca_nar).into();
        let recursive_ca = CAHash::Nar(NixHash::Sha256(ca_nar_sha256));
        let squatted_path = make_store_path("ca-recursive-1.0", 0xfe);
        let squatted_info = WireUnkeyedValidPathInfo {
            deriver: String::new(),
            nar_hash_hex: data_encoding::HEXLOWER.encode(&ca_nar_sha256),
            references: Vec::new(),
            registration_time: 0,
            nar_size: ca_nar.len() as u64,
            ultimate: false,
            sigs: Vec::new(),
            ca: recursive_ca.to_nix_nixbase32_string(),
        };
        let err = send_add_to_store_nar(&mut client, &full(&squatted_path), &squatted_info, false, &ca_nar)
            .await
            .unwrap_err();
        assert!(err.contains("store path mismatch"), "{err}");
        assert!(!client.is_valid_path(&full(&squatted_path)).await);

        // 6. Valid `fixed:r:sha256:` CA with matching hash + matching computed CA store path MUST be
        //    accepted.
        let valid_recursive_sp: StorePath<String> = nix_compat::store_path::build_ca_path_with_store_dir(
            "ca-recursive-1.0",
            &recursive_ca,
            Vec::<String>::new(),
            false,
            "/nix/store",
        )
        .unwrap();
        send_add_to_store_nar(&mut client, &full(&valid_recursive_sp), &squatted_info, false, &ca_nar)
            .await
            .unwrap();
        assert!(client.is_valid_path(&full(&valid_recursive_sp)).await);

        // 7. Valid `fixed:sha256:` flat CA with matching file hash + upstream Nix CA store path MUST be
        //    accepted, while flat CA with tampered file hash or squatted path MUST be rejected.
        let flat_sha256: [u8; 32] = Sha256::digest(ca_content).into();
        let flat_ca = CAHash::Flat(NixHash::Sha256(flat_sha256));
        let valid_flat_sp =
            crate::ingest::derive_nix_ca_store_path("ca-flat-1.0", &flat_ca, &[], "/nix/store").unwrap();
        let flat_info = WireUnkeyedValidPathInfo {
            deriver: String::new(),
            nar_hash_hex: data_encoding::HEXLOWER.encode(&ca_nar_sha256),
            references: Vec::new(),
            registration_time: 0,
            nar_size: ca_nar.len() as u64,
            ultimate: false,
            sigs: Vec::new(),
            ca: flat_ca.to_nix_nixbase32_string(),
        };
        send_add_to_store_nar(&mut client, &full(&valid_flat_sp), &flat_info, false, &ca_nar).await.unwrap();
        assert!(client.is_valid_path(&full(&valid_flat_sp)).await);

        // 8. Unverified `ca=text:...` (forged digest/path) MUST be rejected; verified `build_text_path`
        //    MUST be accepted.
        let fake_text_ca = CAHash::Text([0x11u8; 32]);
        let fake_text_sp = make_store_path("fake-text-1.0", 0xa4);
        let fake_text_info = WireUnkeyedValidPathInfo {
            deriver: String::new(),
            nar_hash_hex: data_encoding::HEXLOWER.encode(&ca_nar_sha256),
            references: Vec::new(),
            registration_time: 0,
            nar_size: ca_nar.len() as u64,
            ultimate: false,
            sigs: Vec::new(),
            ca: fake_text_ca.to_nix_nixbase32_string(),
        };
        let err = send_add_to_store_nar(&mut client, &full(&fake_text_sp), &fake_text_info, false, &ca_nar)
            .await
            .unwrap_err();
        assert!(err.contains("mismatch") || err.contains("verification failed"), "{err}");
        assert!(!client.is_valid_path(&full(&fake_text_sp)).await);

        let text_blake3 = *blake3::hash(ca_content).as_bytes();
        let valid_text_ca = CAHash::Text(text_blake3);
        let valid_text_sp: StorePath<String> = nix_compat::store_path::build_text_path_with_store_dir(
            "verified-text-1.0",
            ca_content,
            Vec::<String>::new(),
            "/nix/store",
        )
        .unwrap();
        let valid_text_info = WireUnkeyedValidPathInfo {
            deriver: String::new(),
            nar_hash_hex: data_encoding::HEXLOWER.encode(&ca_nar_sha256),
            references: Vec::new(),
            registration_time: 0,
            nar_size: ca_nar.len() as u64,
            ultimate: false,
            sigs: Vec::new(),
            ca: valid_text_ca.to_nix_nixbase32_string(),
        };
        send_add_to_store_nar(&mut client, &full(&valid_text_sp), &valid_text_info, false, &ca_nar)
            .await
            .unwrap();
        assert!(client.is_valid_path(&full(&valid_text_sp)).await);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn add_perm_root_rolls_back_on_failure_and_replaces_stale_pins_on_repoint() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(open_test_store(&tmp.path().join("store")).await);
        let state_dir = store.state_dir().to_path_buf();
        let path_a = put_file_path(&store, "root-a-1.0", 0xb1, b"root-a", vec![], None).await;
        let path_b = put_file_path(&store, "root-b-1.0", 0xb2, b"root-b", vec![], None).await;
        let path_c = put_file_path(&store, "root-c-1.0", 0xb3, b"root-c", vec![], None).await;

        let handle =
            start_nix_daemon_server_with_arc(Arc::clone(&store), daemon_config(tmp.path()), None).await.unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;

        let roots_dir = tmp.path().join("roots");
        std::fs::create_dir_all(&roots_dir).unwrap();
        let link = roots_dir.join("current");
        let link_str = link.to_string_lossy().into_owned();

        // Pin `current -> path_a`.
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_PERM_ROOT);
        put_str(&mut req, &full(&path_a.store_path));
        put_str(&mut req, &link_str);
        client.send(&req).await;
        client.stderr().await.unwrap();
        assert_eq!(client.string().await, link_str);

        // Repoint `current -> path_b` and verify `path_a`'s stale pin is cleanly removed!
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_PERM_ROOT);
        put_str(&mut req, &full(&path_b.store_path));
        put_str(&mut req, &link_str);
        client.send(&req).await;
        client.stderr().await.unwrap();
        assert_eq!(client.string().await, link_str);
        assert_eq!(std::fs::read_link(&link).unwrap(), PathBuf::from(full(&path_b.store_path)));

        let reports = crate::roots::list_interest_reports(&state_dir).unwrap();
        let path_a_full = full(&path_a.store_path);
        let path_b_full = full(&path_b.store_path);
        assert!(
            !reports.iter().any(|r| r.logical_path == path_a_full),
            "stale pin for superseded path_a must be removed: {reports:?}"
        );
        assert!(
            reports.iter().any(|r| r.logical_path == path_b_full),
            "new pin for path_b must be present: {reports:?}"
        );

        // Verify FIND_ROOTS reports only path_b for `current`.
        client.send_u64(opcode::FIND_ROOTS).await;
        client.stderr().await.unwrap();
        let count = client.u64().await;
        let mut found = BTreeMap::new();
        for _ in 0..count {
            let k = client.string().await;
            let v = client.string().await;
            found.insert(k, v);
        }
        assert_eq!(found.get(&link_str).map(String::as_str), Some(path_b_full.as_str()));

        // Symlink creation failure (read-only parent dir for non-root) must roll back pin with zero leaks.
        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            let ro_dir = tmp.path().join("ro-roots");
            std::fs::create_dir_all(&ro_dir).unwrap();
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            let ro_link = ro_dir.join("cannot-create");
            let mut req = Vec::new();
            put_u64(&mut req, opcode::ADD_PERM_ROOT);
            put_str(&mut req, &full(&path_c.store_path));
            put_str(&mut req, &ro_link.to_string_lossy());
            client.send(&req).await;
            let err = client.stderr().await.unwrap_err();
            assert!(err.contains("creating permanent GC root symlink"), "{err}");
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

            let reports_after = crate::roots::list_interest_reports(&state_dir).unwrap();
            let path_c_full = full(&path_c.store_path);
            assert!(
                !reports_after.iter().any(|r| r.logical_path == path_c_full),
                "failed AddPermRoot must roll back its pin: {reports_after:?}"
            );
        }

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn query_referrers_enforces_bounded_scan_cap_with_clear_diagnostic() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(open_test_store(&tmp.path().join("store")).await);
        let dep = put_file_path(&store, "cap-dep-1.0", 0xc1, b"d", vec![], None).await;
        let _r1 = put_file_path(&store, "cap-r1-1.0", 0xc2, b"1", vec![dep.store_path.clone()], None).await;
        let _r2 = put_file_path(&store, "cap-r2-1.0", 0xc3, b"2", vec![dep.store_path.clone()], None).await;

        let capped_policy = NixDaemonSecurityPolicy {
            max_referrers_scan: 2,
            ..NixDaemonSecurityPolicy::default()
        };
        let handle =
            start_nix_daemon_server_with_policy(Arc::clone(&store), daemon_config(tmp.path()), None, capped_policy)
                .await
                .unwrap();
        let mut client = TestClient::connect(handle.socket_path(), V137).await;
        let err = client.op_with_path(opcode::QUERY_REFERRERS, &full(&dep.store_path)).await.unwrap_err();
        assert!(err.contains("bounded scan limit of 2"), "{err}");
        handle.shutdown().await.unwrap();
    }
}
