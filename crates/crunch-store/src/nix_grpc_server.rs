//! Native `tonic` gRPC server implementing the `nix.remote.NixRemote` protocol
//! (`proto/nix_remote.proto`, compatible with `Mic92/nix-grpc-store` and `numtide/iets`).
//!
//! Backed by Mantle's [`StoreHandle`] (castore + PathInfo DB), [`crunch_nar`] /
//! `snix_store::nar::write_nar`, optional [`MultiCacheClient`] substitution, and an
//! optional local `/nix/store` (`host_store_root`) fallback.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::io::BufReader;
use std::io::Cursor;
use std::io::Read;
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use async_compression::tokio::bufread::BzDecoder;
use crunch_nar::CaseHackPolicy;
use crunch_nar::FilesystemNarRequest;
use futures::Stream;
use futures::StreamExt;
use nix_compat::nar::writer::sync as nar_writer;
use nix_compat::narinfo::NarInfo;
use nix_compat::narinfo::Signature;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::nixbase32;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use sha2::Digest as _;
use sha2::Sha256;
use snix_store::nar::ingest_nar_and_hash;
use snix_store::path_info::PathInfo;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;
use tonic::transport::Server;

use crate::Error;
use crate::StoreHandle;
use crate::StoreMutationGuard;
use crate::cache_auth::CacheAuthConfig;
use crate::export_castore_to_disk;
use crate::multi_cache::MultiCacheClient;
use crate::multi_cache::MultiCachePullOptions;

/// Generated protobuf and tonic gRPC service types for `nix.remote`.
#[allow(clippy::all, dead_code, missing_docs, unused_qualifications)]
pub mod proto {
    tonic::include_proto!("nix.remote");
}

use proto::AddMultipleChunk;
use proto::AddMultipleReply;
use proto::Assigned;
use proto::BuildDerivationChunk;
use proto::BuildDerivationDone;
use proto::BuildDerivationRequest;
use proto::Chunk;
use proto::ClientMsgs;
use proto::FetchNarsRequest;
use proto::GetBuildLogChunk;
use proto::GetBuildLogRequest;
use proto::NarFrame;
use proto::PathInfo as ProtoPathInfo;
use proto::QueryMissingReply;
use proto::QueryMissingRequest;
use proto::QueryPathInfosReply;
use proto::QueryPathInfosRequest;
use proto::QueryValidPathsReply;
use proto::QueryValidPathsRequest;
use proto::SchedCmds;
use proto::SchedMsg;
use proto::SchedMsgs;
use proto::StoreInfoReply;
use proto::StoreInfoRequest;
use proto::WorkerMsgs;
use proto::build_derivation_chunk;
use proto::client_msg;
use proto::nix_remote_server::NixRemote;
use proto::nix_remote_server::NixRemoteServer;
use proto::sched_msg;
use proto::scheduler_server::Scheduler;
use proto::scheduler_server::SchedulerServer;

const MAX_GRPC_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_WIRE_STRING_BYTES: u64 = 64 * 1024 * 1024;
const MAX_WIRE_LIST_ITEMS: u64 = 1_048_576;
const MAX_ADD_MULTIPLE_COMPRESSED_BYTES: usize = 512 * 1024 * 1024;
const MAX_ADD_MULTIPLE_DECOMPRESSED_BYTES: usize = 1024 * 1024 * 1024;
const MAX_ADD_MULTIPLE_ENTRIES: u64 = 65_536;
const MAX_HOST_NAR_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_HOST_REFERENCE_SCAN_FILES: usize = 4096;
const MAX_HOST_REFERENCE_SCAN_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BUILD_LOG_BYTES: u64 = 64 * 1024 * 1024;
const FETCH_NAR_FRAME_BYTES: usize = 256 * 1024;
const BUILD_LOG_CHUNK_BYTES: usize = 64 * 1024;
const DEFAULT_ZSTD_LEVEL: i32 = 3;
const NIX_STORE_HASH_LEN: usize = 32;
const GRPC_MUTATION_LOCK_TIMEOUT_MS: u64 = 30_000;
static GRPC_STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// Security policy for [`NixRemoteService`] and [`start_nix_grpc_server_with_policy`].
#[derive(Clone, Default)]
pub struct NixGrpcSecurityPolicy {
    /// Optional shared bearer token required on every gRPC RPC (`Authorization: Bearer <token>`).
    /// Mandatory when binding to any non-loopback address.
    pub bearer_token: Option<String>,
    /// Allow `AddMultipleToStore` with `repair: true` to replace an existing `PathInfo` with a
    /// different `nar_sha256` (still requires cryptographic signature verification against
    /// `trusted_public_keys`). Default: `false` (fail-closed).
    pub allow_repair_overwrite: bool,
}

impl std::fmt::Debug for NixGrpcSecurityPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NixGrpcSecurityPolicy")
            .field("bearer_token", &self.bearer_token.as_ref().map(|_| "<redacted>"))
            .field("allow_repair_overwrite", &self.allow_repair_overwrite)
            .finish()
    }
}

fn constant_time_eq_bytes(provided: &[u8], expected: &[u8]) -> bool {
    if provided.len() != expected.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&a, &b) in provided.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Configuration for [`NixRemoteService`] and [`start_nix_grpc_server`].
#[derive(Clone, Debug)]
pub struct NixGrpcServerConfig {
    /// Logical store prefix (typically `"/nix/store"`).
    pub store_dir: String,
    /// Value reported by `StoreInfo` (`trusted`).
    pub trusted: bool,
    /// Optional binary cache substituter URLs (`http://`, `https://`, `file://`, or local dirs).
    pub substituters: Vec<String>,
    /// Optional trusted Ed25519 public keys (`<name>:<base64>`) for substituter verification.
    pub trusted_public_keys: Vec<String>,
    /// Optional local host store directory (e.g. `/nix/store`) used as a read-through fallback
    /// and optional materialization target.
    pub host_store_root: Option<PathBuf>,
    /// Optional directory containing derivation build logs (`<drv>.log`, `<drv>.bz2`, or
    /// `<2-char>/<rest>.bz2`).
    pub build_logs_dir: Option<PathBuf>,
}

impl Default for NixGrpcServerConfig {
    fn default() -> Self {
        Self {
            store_dir: "/nix/store".to_string(),
            trusted: true,
            substituters: Vec::new(),
            trusted_public_keys: Vec::new(),
            host_store_root: None,
            build_logs_dir: None,
        }
    }
}

impl NixGrpcServerConfig {
    /// Construct a default gRPC server configuration using `store`'s store prefix.
    #[must_use]
    pub fn for_store(store: &StoreHandle) -> Self {
        Self {
            store_dir: store.store_dir().to_string(),
            ..Self::default()
        }
    }
}

/// Wire-format `UnkeyedValidPathInfo` at Nix worker protocol 1.16.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireUnkeyedValidPathInfo {
    /// Full deriver store path (e.g. `"/nix/store/<hash>-<name>.drv"`), or empty if absent.
    pub deriver: String,
    /// 64-character lowercase hex SHA-256 of the NAR.
    pub nar_hash_hex: String,
    /// Full store paths referenced by this path.
    pub references: Vec<String>,
    /// Unix registration timestamp in seconds (`0` if unknown).
    pub registration_time: u64,
    /// Uncompressed NAR size in bytes.
    pub nar_size: u64,
    /// Whether this path was built locally ("ultimate").
    pub ultimate: bool,
    /// Nix signatures (`<key-name>:<base64>`).
    pub sigs: Vec<String>,
    /// Optional content-address string (e.g. `"fixed:r:sha256:<nix32>"`), or empty.
    pub ca: String,
}

/// Wire-format `ValidPathInfo` (`path` + `UnkeyedValidPathInfo`) used by `AddMultipleToStore`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireValidPathInfo {
    /// Full store path (`"<store_dir>/<hash>-<name>"`).
    pub path: String,
    /// Unkeyed path metadata fields.
    pub info: WireUnkeyedValidPathInfo,
}

/// One declared output inside a wire-format `BasicDerivation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireBasicDerivationOutput {
    pub name: String,
    pub path: String,
    pub hash_algo: String,
    pub hash: String,
}

/// Wire-format `BasicDerivation` carried in `BuildDerivationRequest.drv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireBasicDerivation {
    pub outputs: Vec<WireBasicDerivationOutput>,
    pub input_srcs: Vec<String>,
    pub platform: String,
    pub builder: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// Wire-format `BuildResult` at protocol 1.37 carried in `BuildDerivationDone.result`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WireBuildResult {
    /// Nix `BuildResult::Status` discriminant (`0` = Built, `1` = Substituted, `2` = AlreadyValid,
    /// `3` = PermanentFailure, `6` = TransientFailure, etc.).
    pub status: u64,
    pub error_msg: String,
    pub times_built: u64,
    pub is_non_deterministic: bool,
    pub start_time: u64,
    pub stop_time: u64,
    pub cpu_user_us: Option<u64>,
    pub cpu_system_us: Option<u64>,
    /// Output name -> full store path.
    pub built_outputs: BTreeMap<String, String>,
}

/// Input passed to an attached [`BuildDerivationHook`].
#[derive(Debug, Clone)]
pub struct BuildDerivationHookRequest {
    pub drv_path: String,
    pub drv_wire_bytes: Vec<u8>,
    pub parsed_drv: WireBasicDerivation,
    pub build_mode: u32,
    pub protocol: u32,
    pub assign_id: u64,
    pub build_timeout: u64,
    pub max_silent_time: u64,
}

/// Output returned by an attached [`BuildDerivationHook`].
#[derive(Debug, Clone)]
pub struct BuildDerivationHookOutput {
    /// Optional stdenv phase names emitted before build completion.
    pub phases: Vec<String>,
    /// Raw builder log lines streamed back as `BuildDerivationChunk::log_line`.
    pub log_lines: Vec<Vec<u8>>,
    /// Wire-encoded build verdict.
    pub result: WireBuildResult,
    /// Optional built output path infos to send along in `BuildDerivationDone.outputs`.
    /// Entries are `(store_path_base_name, WireUnkeyedValidPathInfo)`.
    pub outputs: Vec<(String, WireUnkeyedValidPathInfo)>,
}

/// Optional derivation build callback injected by higher-level crates (e.g. Mantle's
/// `foreign_realization` builder) without creating circular crate dependencies.
#[async_trait::async_trait]
pub trait BuildDerivationHook: Send + Sync {
    async fn build_derivation(&self, request: BuildDerivationHookRequest) -> Result<BuildDerivationHookOutput, Status>;
}

/// Handle to a running background `nix.remote.NixRemote` gRPC server.
pub struct NixGrpcServerHandle {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Result<(), Error>>>,
}

impl NixGrpcServerHandle {
    /// Bound socket address of the listening gRPC server.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// `grpc://<addr>` URL suitable for `iets --builder grpc://...`.
    #[must_use]
    pub fn grpc_url(&self) -> String {
        format!("grpc://{}", self.addr)
    }

    /// `http://<addr>` endpoint URL suitable for `tonic::transport::Endpoint`.
    #[must_use]
    pub fn http_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Trigger graceful shutdown and wait for the background server task to exit.
    pub async fn shutdown(mut self) -> Result<(), Error> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.await.map_err(|err| Error::Store(format!("nix gRPC server task panicked: {err}")))??;
        }
        Ok(())
    }
}

impl Drop for NixGrpcServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// `tonic` gRPC service implementing `nix.remote.NixRemote` and `nix.remote.Scheduler`
/// backed by Mantle's [`StoreHandle`].
#[derive(Clone)]
pub struct NixRemoteService {
    store: Arc<StoreHandle>,
    config: NixGrpcServerConfig,
    security: NixGrpcSecurityPolicy,
    mutation_mutex: Arc<tokio::sync::Mutex<()>>,
    build_hook: Option<Arc<dyn BuildDerivationHook>>,
    advertise_addr: String,
    next_assign_id: Arc<AtomicU64>,
}

impl NixRemoteService {
    /// Create a new [`NixRemoteService`] backed by `store` and `config`.
    #[must_use]
    pub fn new(store: Arc<StoreHandle>, config: NixGrpcServerConfig) -> Self {
        Self {
            store,
            config,
            security: NixGrpcSecurityPolicy::default(),
            mutation_mutex: Arc::new(tokio::sync::Mutex::new(())),
            build_hook: None,
            advertise_addr: "127.0.0.1:0".to_string(),
            next_assign_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Attach an explicit [`NixGrpcSecurityPolicy`].
    #[must_use]
    pub fn with_security_policy(mut self, security: NixGrpcSecurityPolicy) -> Self {
        self.security = security;
        self
    }

    /// Require a shared bearer token on every gRPC RPC.
    #[must_use]
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.security.bearer_token = Some(token.into());
        self
    }

    /// Control whether `AddMultipleToStore(repair: true)` may replace an existing `PathInfo`
    /// (signature verification against `trusted_public_keys` is still mandatory).
    #[must_use]
    pub fn with_allow_repair_overwrite(mut self, allow: bool) -> Self {
        self.security.allow_repair_overwrite = allow;
        self
    }

    fn authorize_request(&self, metadata: &tonic::metadata::MetadataMap) -> Result<(), Status> {
        let Some(expected) = self.security.bearer_token.as_deref().map(str::trim).filter(|t| !t.is_empty()) else {
            return Ok(());
        };
        let Some(raw_header) = metadata.get("authorization").and_then(|v| v.to_str().ok()) else {
            return Err(Status::unauthenticated("missing Authorization bearer token"));
        };
        let mut parts = raw_header.trim().splitn(2, char::is_whitespace);
        let scheme = parts.next().unwrap_or("");
        let token = parts.next().map(str::trim).unwrap_or("");
        if !scheme.eq_ignore_ascii_case("bearer") || !constant_time_eq_bytes(token.as_bytes(), expected.as_bytes()) {
            return Err(Status::unauthenticated("invalid Authorization bearer token"));
        }
        Ok(())
    }

    /// Attach an optional [`BuildDerivationHook`] to execute `BuildDerivation` RPCs.
    #[must_use]
    pub fn with_build_hook(mut self, hook: Arc<dyn BuildDerivationHook>) -> Self {
        self.build_hook = Some(hook);
        self
    }

    /// Set the worker address advertised in `nix.remote.Scheduler/Schedule` `Assigned` replies
    /// (typically the server's bound `IP:port`, e.g. `"127.0.0.1:50051"`).
    #[must_use]
    pub fn with_advertise_addr(mut self, addr: impl Into<String>) -> Self {
        self.advertise_addr = addr.into();
        self
    }

    /// Access the server configuration.
    #[must_use]
    pub fn config(&self) -> &NixGrpcServerConfig {
        &self.config
    }

    /// Wrap this service in a configured `NixRemoteServer` with generous message limits.
    #[must_use]
    pub fn into_server(self) -> NixRemoteServer<Self> {
        NixRemoteServer::new(self)
            .max_decoding_message_size(MAX_GRPC_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_GRPC_MESSAGE_BYTES)
    }

    /// Wrap this service in a configured `SchedulerServer` with generous message limits.
    #[must_use]
    pub fn into_scheduler_server(self) -> SchedulerServer<Self> {
        SchedulerServer::new(self)
            .max_decoding_message_size(MAX_GRPC_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_GRPC_MESSAGE_BYTES)
    }

    fn store_dir(&self) -> &str {
        self.config.store_dir.trim_end_matches('/')
    }

    fn parse_requested_store_path(&self, raw: &str) -> Result<StorePath<String>, Status> {
        let store_dir = self.store_dir();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(Status::invalid_argument("empty store path"));
        }
        let base_name = if let Some(rest) = trimmed.strip_prefix(store_dir) {
            rest.strip_prefix('/').unwrap_or(trimmed)
        } else if trimmed.starts_with('/') {
            return Err(Status::invalid_argument(format!(
                "store path '{trimmed}' does not match store dir '{store_dir}'"
            )));
        } else {
            trimmed
        };
        if base_name.contains('/') || base_name.contains('\\') || base_name.contains('\0') {
            return Err(Status::invalid_argument(format!(
                "store path base name '{base_name}' contains invalid path characters"
            )));
        }
        StorePath::from_bytes(base_name.as_bytes())
            .map_err(|err| Status::invalid_argument(format!("invalid store path '{raw}': {err}")))
    }

    async fn lookup_store_path_info(&self, path: &StorePath<String>) -> Result<Option<PathInfo>, Status> {
        let existing = self
            .store
            .pathinfo_service()
            .get(*path.digest())
            .await
            .map_err(|err| Status::internal(format!("pathinfo lookup failed for {path}: {err}")))?;
        Ok(existing.filter(|pi| pi.store_path == *path))
    }

    fn host_store_candidate(&self, path: &StorePath<String>) -> Option<PathBuf> {
        let root = self.config.host_store_root.as_ref()?;
        let candidate = root.join(path.to_string());
        if fs::symlink_metadata(&candidate).is_ok() {
            Some(candidate)
        } else {
            None
        }
    }

    async fn is_locally_valid(&self, path: &StorePath<String>) -> Result<bool, Status> {
        if self.lookup_store_path_info(path).await?.is_some() {
            return Ok(true);
        }
        Ok(self.host_store_candidate(path).is_some())
    }

    async fn try_substitute_missing(&self, missing: &[StorePath<String>]) {
        if missing.is_empty() || self.config.substituters.is_empty() {
            return;
        }
        let Ok(trusted_keys) = parse_verifying_keys(&self.config.trusted_public_keys) else {
            tracing::warn!("nix_grpc_server: invalid trusted_public_keys; skipping substitution");
            return;
        };
        if trusted_keys.is_empty() {
            tracing::warn!("nix_grpc_server: refusing substitution because trusted_public_keys is empty (fail-closed)");
            return;
        }
        let options = MultiCachePullOptions {
            cache_urls: self.config.substituters.clone(),
            trusted_public_keys: trusted_keys,
            auth: CacheAuthConfig::default(),
            trust_unsigned: false,
            store_prefix: self.store_dir().to_string(),
        };
        let mut client = match MultiCacheClient::preflight(&self.store, options).await {
            Ok(client) => client,
            Err(err) => {
                tracing::warn!("nix_grpc_server: multi-cache preflight failed during substitution: {err}");
                return;
            }
        };
        if let Err(err) = client.import_paths(&self.store, missing).await {
            tracing::warn!("nix_grpc_server: multi-cache import failed during substitution: {err}");
        }
    }

    async fn probe_substituter_narinfo(&self, path: &StorePath<String>) -> Option<(u64, u64)> {
        if self.config.substituters.is_empty() || self.config.trusted_public_keys.is_empty() {
            return None;
        }
        let Ok(trusted_keys) = parse_verifying_keys(&self.config.trusted_public_keys) else {
            tracing::warn!("nix_grpc_server: invalid trusted_public_keys; refusing substituter probe");
            return None;
        };
        if trusted_keys.is_empty() {
            return None;
        }
        let pull_options = crate::pull::PullOptions {
            trust_unsigned: false,
            trusted_public_keys: trusted_keys,
        };
        let store_dir = self.store_dir();
        let hash_b32 = nixbase32::encode(path.digest());
        let http_client = reqwest::Client::new();
        for raw_url in &self.config.substituters {
            let trimmed = raw_url.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let url = format!("{trimmed}/{hash_b32}.narinfo");
                if let Ok(resp) = http_client.get(&url).send().await
                    && resp.status().is_success()
                    && let Ok(text) = resp.text().await
                    && let Ok(parsed) = NarInfo::parse_with_store_dir(&text, store_dir)
                    && parsed.store_path == path.as_ref()
                    && crate::pull::verify_narinfo_signatures(&parsed, store_dir, &pull_options)
                {
                    let dl = parsed.file_size.unwrap_or(parsed.nar_size);
                    return Some((dl, parsed.nar_size));
                }
            } else {
                let dir_path =
                    trimmed.strip_prefix("file://").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(trimmed));
                let narinfo_path = dir_path.join(format!("{hash_b32}.narinfo"));
                if let Ok(text) = tokio::fs::read_to_string(&narinfo_path).await
                    && let Ok(parsed) = NarInfo::parse_with_store_dir(&text, store_dir)
                    && parsed.store_path == path.as_ref()
                    && crate::pull::verify_narinfo_signatures(&parsed, store_dir, &pull_options)
                {
                    let dl = parsed.file_size.unwrap_or(parsed.nar_size);
                    return Some((dl, parsed.nar_size));
                }
            }
        }
        None
    }

    async fn resolve_wire_path_info(
        &self,
        path: &StorePath<String>,
    ) -> Result<Option<WireUnkeyedValidPathInfo>, Status> {
        let store_dir = self.store_dir();
        if let Some(pi) = self.lookup_store_path_info(path).await? {
            return Ok(Some(wire_info_from_path_info(&pi, store_dir)));
        }
        if let Some(physical_path) = self.host_store_candidate(path) {
            let wire_info = compute_host_wire_path_info(physical_path, store_dir.to_string()).await?;
            return Ok(Some(wire_info));
        }
        Ok(None)
    }

    async fn serialize_store_path_nar(&self, path: &StorePath<String>) -> Result<Vec<u8>, Status> {
        if let Some(pi) = self.lookup_store_path_info(path).await? {
            let mut nar_bytes = Vec::with_capacity(usize::try_from(pi.nar_size).unwrap_or(0).min(1024 * 1024));
            self.store
                .render_nar(&pi.node, &mut nar_bytes)
                .await
                .map_err(|err| Status::internal(format!("rendering NAR for {path}: {err}")))?;
            return Ok(nar_bytes);
        }
        if let Some(physical_path) = self.host_store_candidate(path) {
            let nar_bytes = tokio::task::spawn_blocking(move || encode_filesystem_nar(&physical_path))
                .await
                .map_err(|err| Status::internal(format!("filesystem NAR task panicked: {err}")))?
                .map_err(|err| Status::internal(format!("serializing host NAR for {path}: {err}")))?;
            return Ok(nar_bytes);
        }
        Err(Status::not_found(format!("store path '{path}' not found")))
    }
}

#[tonic::async_trait]
impl NixRemote for NixRemoteService {
    type ConnectStream = Pin<Box<dyn Stream<Item = Result<Chunk, Status>> + Send + 'static>>;
    type FetchNarsStream = Pin<Box<dyn Stream<Item = Result<NarFrame, Status>> + Send + 'static>>;
    type BuildDerivationStream = Pin<Box<dyn Stream<Item = Result<BuildDerivationChunk, Status>> + Send + 'static>>;
    type GetBuildLogStream = Pin<Box<dyn Stream<Item = Result<GetBuildLogChunk, Status>> + Send + 'static>>;

    async fn connect(&self, request: Request<Streaming<Chunk>>) -> Result<Response<Self::ConnectStream>, Status> {
        self.authorize_request(request.metadata())?;
        Err(Status::unimplemented(
            "use typed NixRemote RPCs (QueryValidPaths, QueryPathInfos, FetchNars, AddMultipleToStore, BuildDerivation)",
        ))
    }

    async fn store_info(&self, request: Request<StoreInfoRequest>) -> Result<Response<StoreInfoReply>, Status> {
        self.authorize_request(request.metadata())?;
        Ok(Response::new(StoreInfoReply {
            trusted: Some(self.config.trusted),
        }))
    }

    async fn query_valid_paths(
        &self,
        request: Request<QueryValidPathsRequest>,
    ) -> Result<Response<QueryValidPathsReply>, Status> {
        self.authorize_request(request.metadata())?;
        let req = request.into_inner();
        let mut parsed = Vec::with_capacity(req.paths.len());
        for raw in &req.paths {
            let sp = self.parse_requested_store_path(raw)?;
            parsed.push(sp);
        }

        let mut valid_flags = vec![false; parsed.len()];
        let mut missing = Vec::new();
        for (idx, sp) in parsed.iter().enumerate() {
            if self.is_locally_valid(sp).await? {
                valid_flags[idx] = true;
            } else {
                missing.push(sp.clone());
            }
        }

        if req.substitute && !missing.is_empty() && !self.config.substituters.is_empty() {
            self.try_substitute_missing(&missing).await;
            for (idx, sp) in parsed.iter().enumerate() {
                if !valid_flags[idx] && self.is_locally_valid(sp).await? {
                    valid_flags[idx] = true;
                }
            }
        }

        let mut valid_paths = Vec::new();
        for (idx, sp) in parsed.into_iter().enumerate() {
            if valid_flags[idx] {
                valid_paths.push(sp.to_string());
            }
        }

        Ok(Response::new(QueryValidPathsReply { paths: valid_paths }))
    }

    async fn query_path_infos(
        &self,
        request: Request<QueryPathInfosRequest>,
    ) -> Result<Response<QueryPathInfosReply>, Status> {
        self.authorize_request(request.metadata())?;
        let req = request.into_inner();
        let mut infos = Vec::with_capacity(req.paths.len());
        for raw in &req.paths {
            let sp = self.parse_requested_store_path(raw)?;
            if let Some(wire_info) = self.resolve_wire_path_info(&sp).await? {
                let mut encoded = Vec::new();
                encode_unkeyed_valid_path_info(&mut encoded, &wire_info)
                    .map_err(|err| Status::internal(format!("encoding UnkeyedValidPathInfo for {sp}: {err}")))?;
                infos.push(ProtoPathInfo {
                    path: sp.to_string(),
                    info: encoded,
                });
            }
        }
        Ok(Response::new(QueryPathInfosReply { infos }))
    }

    async fn fetch_nars(&self, request: Request<FetchNarsRequest>) -> Result<Response<Self::FetchNarsStream>, Status> {
        self.authorize_request(request.metadata())?;
        let req = request.into_inner();
        let mut parsed_paths = Vec::with_capacity(req.paths.len());
        for raw in &req.paths {
            parsed_paths.push(self.parse_requested_store_path(raw)?);
        }

        // Pre-validate presence of every requested path before opening the stream so missing
        // paths fail fast with Status::not_found.
        let mut raw_nars = Vec::with_capacity(parsed_paths.len());
        for sp in &parsed_paths {
            raw_nars.push(self.serialize_store_path_nar(sp).await?);
        }

        let (tx, rx) = mpsc::channel::<Result<NarFrame, Status>>(8);
        tokio::task::spawn_blocking(move || {
            if raw_nars.is_empty() {
                return;
            }
            let mut encoder = match zstd::stream::write::Encoder::new(Vec::new(), DEFAULT_ZSTD_LEVEL) {
                Ok(enc) => Some(enc),
                Err(err) => {
                    let _ = tx.blocking_send(Err(Status::internal(format!("initializing zstd encoder: {err}"))));
                    return;
                }
            };

            let total_paths = raw_nars.len();
            for (path_idx, nar_bytes) in raw_nars.into_iter().enumerate() {
                let path_index = match u32::try_from(path_idx) {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = tx.blocking_send(Err(Status::invalid_argument("too many paths in FetchNars")));
                        return;
                    }
                };
                let is_last_path = path_idx + 1 == total_paths;
                let chunks: Vec<&[u8]> = if nar_bytes.is_empty() {
                    vec![&[][..]]
                } else {
                    nar_bytes.chunks(FETCH_NAR_FRAME_BYTES).collect()
                };
                let chunk_count = chunks.len();

                for (chunk_idx, chunk) in chunks.into_iter().enumerate() {
                    let is_last_chunk = chunk_idx + 1 == chunk_count;
                    let Some(enc) = encoder.as_mut() else {
                        return;
                    };
                    if let Err(err) = enc.write_all(chunk) {
                        let _ = tx.blocking_send(Err(Status::internal(format!("zstd write failed: {err}"))));
                        return;
                    }
                    let frame_bytes = if is_last_path && is_last_chunk {
                        let Some(final_enc) = encoder.take() else {
                            return;
                        };
                        match final_enc.finish() {
                            Ok(final_buf) => final_buf,
                            Err(err) => {
                                let _ = tx.blocking_send(Err(Status::internal(format!("zstd finish failed: {err}"))));
                                return;
                            }
                        }
                    } else {
                        if let Err(err) = enc.flush() {
                            let _ = tx.blocking_send(Err(Status::internal(format!("zstd flush failed: {err}"))));
                            return;
                        }
                        std::mem::take(enc.get_mut())
                    };

                    if tx
                        .blocking_send(Ok(NarFrame {
                            path_index,
                            data: frame_bytes,
                            eof: is_last_chunk,
                        }))
                        .is_err()
                    {
                        return;
                    }
                    if is_last_path && is_last_chunk {
                        return;
                    }
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn add_multiple_to_store(
        &self,
        request: Request<Streaming<AddMultipleChunk>>,
    ) -> Result<Response<AddMultipleReply>, Status> {
        self.authorize_request(request.metadata())?;
        let mut stream = request.into_inner();
        let mut repair = false;
        let mut check_sigs = true;
        let mut saw_first = false;
        let mut compressed = Vec::new();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if !saw_first {
                repair = chunk.repair;
                check_sigs = chunk.check_sigs;
                saw_first = true;
            }
            if compressed.len().saturating_add(chunk.data.len()) > MAX_ADD_MULTIPLE_COMPRESSED_BYTES {
                return Err(Status::resource_exhausted(format!(
                    "AddMultipleToStore compressed stream exceeds limit of {MAX_ADD_MULTIPLE_COMPRESSED_BYTES} bytes"
                )));
            }
            compressed.extend_from_slice(&chunk.data);
        }

        if compressed.is_empty() {
            return Err(Status::invalid_argument("AddMultipleToStore stream carried no zstd data"));
        }

        let trusted_keys = parse_verifying_keys(&self.config.trusted_public_keys)
            .map_err(|err| Status::failed_precondition(format!("invalid trusted_public_keys configuration: {err}")))?;
        let require_sigs = check_sigs || !self.config.trusted || repair;
        if require_sigs && trusted_keys.is_empty() {
            return Err(Status::permission_denied(
                "AddMultipleToStore requires signature verification, but no trusted_public_keys are configured",
            ));
        }

        let decompressed = tokio::task::spawn_blocking(move || {
            decompress_zstd_bounded(&compressed, MAX_ADD_MULTIPLE_DECOMPRESSED_BYTES)
        })
        .await
        .map_err(|err| Status::internal(format!("zstd decompression task panicked: {err}")))?
        .map_err(|err| Status::invalid_argument(format!("invalid zstd stream in AddMultipleToStore: {err}")))?;

        let store_dir = self.store_dir().to_string();
        let mut cursor = Cursor::new(decompressed.as_slice());
        let entry_count = read_wire_u64(&mut cursor)
            .map_err(|err| Status::invalid_argument(format!("reading AddMultipleToStore count: {err}")))?;
        if entry_count > MAX_ADD_MULTIPLE_ENTRIES {
            return Err(Status::invalid_argument(format!(
                "AddMultipleToStore entry count {entry_count} exceeds limit {MAX_ADD_MULTIPLE_ENTRIES}"
            )));
        }

        // Acquire in-process + cross-process store mutation lock around existence checks,
        // atomic materialization, and PathInfo commit.
        let _inproc_guard = self.mutation_mutex.lock().await;
        let state_dir = self.store.state_dir().to_path_buf();
        let _file_guard = if !state_dir.as_os_str().is_empty() {
            Some(
                tokio::task::spawn_blocking(move || {
                    StoreMutationGuard::acquire_wait_bounded(
                        &state_dir,
                        "nix-grpc-add-multiple",
                        GRPC_MUTATION_LOCK_TIMEOUT_MS,
                    )
                })
                .await
                .map_err(|err| Status::internal(format!("store mutation lock task panicked: {err}")))?
                .map_err(|err| Status::aborted(format!("acquiring store mutation lock: {err}")))?,
            )
        } else {
            None
        };

        for idx in 0..entry_count {
            let wire_vpi = decode_valid_path_info(&mut cursor)
                .map_err(|err| Status::invalid_argument(format!("decoding ValidPathInfo at index {idx}: {err}")))?;
            let store_path = self.parse_requested_store_path(&wire_vpi.path)?;
            let expected_nar_sha256 = parse_wire_nar_hash_sha256(&wire_vpi.info.nar_hash_hex)
                .map_err(|err| Status::invalid_argument(format!("invalid nar_hash for {store_path}: {err}")))?;

            let nar_len = usize::try_from(wire_vpi.info.nar_size)
                .map_err(|_| Status::invalid_argument(format!("nar_size overflow for {store_path}")))?;
            let pos = usize::try_from(cursor.position()).unwrap_or(decompressed.len());
            let end = pos
                .checked_add(nar_len)
                .ok_or_else(|| Status::invalid_argument(format!("nar_size bounds overflow for {store_path}")))?;
            if end > decompressed.len() {
                return Err(Status::invalid_argument(format!(
                    "truncated NAR payload for {store_path}: expected {nar_len} bytes, only {} remaining",
                    decompressed.len().saturating_sub(pos)
                )));
            }
            let nar_slice = &decompressed[pos..end];
            cursor.set_position(end as u64);

            let observed_sha256: [u8; 32] = Sha256::digest(nar_slice).into();
            if observed_sha256 != expected_nar_sha256 {
                return Err(Status::invalid_argument(format!(
                    "NAR hash mismatch for {store_path}: expected {}, observed {}",
                    data_encoding::HEXLOWER.encode(&expected_nar_sha256),
                    data_encoding::HEXLOWER.encode(&observed_sha256),
                )));
            }

            let mut references = Vec::with_capacity(wire_vpi.info.references.len());
            for raw_ref in &wire_vpi.info.references {
                references.push(self.parse_requested_store_path(raw_ref)?);
            }

            let mut signatures = Vec::with_capacity(wire_vpi.info.sigs.len());
            for raw_sig in &wire_vpi.info.sigs {
                let sig = Signature::<String>::parse(raw_sig).map_err(|err| {
                    Status::invalid_argument(format!("invalid signature '{raw_sig}' for {store_path}: {err}"))
                })?;
                signatures.push(sig);
            }

            // Verify Ed25519 signature(s) against trusted_public_keys BEFORE ingesting or mutating state.
            let sig_verified = if !trusted_keys.is_empty() {
                let sp_ref = store_path.as_ref();
                let ref_refs: Vec<_> = references.iter().map(StorePath::as_ref).collect();
                let fp = nix_compat::narinfo::fingerprint_with_store_dir(
                    &sp_ref,
                    &expected_nar_sha256,
                    wire_vpi.info.nar_size,
                    ref_refs.iter(),
                    &store_dir,
                );
                signatures.iter().any(|sig| trusted_keys.iter().any(|key| key.verify(&fp, &sig.as_ref())))
            } else {
                false
            };

            if require_sigs && !sig_verified {
                return Err(Status::permission_denied(format!(
                    "AddMultipleToStore signature verification failed for {store_path}"
                )));
            }

            // Refuse to overwrite an existing PathInfo with a different nar_sha256/nar_size unless
            // repair overwrite is explicitly enabled in security policy AND signature-verified.
            let existing = self
                .store
                .pathinfo_service()
                .get(*store_path.digest())
                .await
                .map_err(|err| Status::internal(format!("checking existing PathInfo for {store_path}: {err}")))?;
            if let Some(existing_pi) = &existing
                && (existing_pi.nar_sha256 != expected_nar_sha256 || existing_pi.nar_size != wire_vpi.info.nar_size)
                && !(repair && self.security.allow_repair_overwrite && sig_verified)
            {
                return Err(Status::already_exists(format!(
                    "store path {store_path} already exists with a different NAR digest; refusing overwrite"
                )));
            }

            let ca = if wire_vpi.info.ca.is_empty() {
                None
            } else {
                Some(parse_wire_ca_hash(&wire_vpi.info.ca).map_err(|err| {
                    Status::invalid_argument(format!("invalid CA field '{}' for {store_path}: {err}", wire_vpi.info.ca))
                })?)
            };

            let mut nar_reader = Cursor::new(nar_slice);
            let (node, ingested_sha256, ingested_size) =
                ingest_nar_and_hash(self.store.blob_service(), self.store.directory_service(), &mut nar_reader, &ca)
                    .await
                    .map_err(|err| Status::invalid_argument(format!("NAR ingestion failed for {store_path}: {err}")))?;

            if ingested_sha256 != expected_nar_sha256 || ingested_size != wire_vpi.info.nar_size {
                return Err(Status::invalid_argument(format!("ingested NAR digest/size mismatch for {store_path}")));
            }

            let deriver = if wire_vpi.info.deriver.is_empty() {
                None
            } else {
                Some(parse_wire_deriver_store_path(&wire_vpi.info.deriver, &store_dir)?)
            };

            // Materialize atomically via sibling temp + fsync + rename BEFORE committing PathInfo to redb.
            if let Some(host_root) = &self.config.host_store_root
                && dir_is_writable(host_root)
            {
                let dest = host_root.join(store_path.to_string());
                let allow_replace = repair && self.security.allow_repair_overwrite && sig_verified;
                let should_export = allow_replace || fs::symlink_metadata(&dest).is_err();
                if should_export {
                    materialize_grpc_node_atomically(
                        host_root,
                        &store_path.to_string(),
                        &node,
                        &self.store.blob_service(),
                        &self.store.directory_service(),
                        allow_replace,
                    )
                    .await
                    .map_err(|err| {
                        Status::internal(format!("materializing {store_path} into host_store_root: {err}"))
                    })?;
                }
            }

            let path_info = PathInfo {
                store_path: store_path.clone(),
                node: node.clone(),
                references,
                nar_size: ingested_size,
                nar_sha256: ingested_sha256,
                signatures,
                deriver,
                ca,
            };

            self.store
                .pathinfo_service()
                .put(path_info)
                .await
                .map_err(|err| Status::internal(format!("persisting PathInfo for {store_path}: {err}")))?;
        }

        Ok(Response::new(AddMultipleReply {}))
    }

    async fn query_missing(
        &self,
        request: Request<QueryMissingRequest>,
    ) -> Result<Response<QueryMissingReply>, Status> {
        self.authorize_request(request.metadata())?;
        let req = request.into_inner();
        let store_dir = self.store_dir();

        let mut will_build = Vec::new();
        let mut will_substitute = Vec::new();
        let mut unknown = Vec::new();
        let mut download_size: u64 = 0;
        let mut nar_size: u64 = 0;

        for target in &req.targets {
            let (raw_path, _outputs) = match target.rsplit_once('!') {
                Some((lhs, rhs)) => (lhs, Some(rhs)),
                None => (target.as_str(), None),
            };
            let sp = self.parse_requested_store_path(raw_path)?;
            let full_path = format!("{store_dir}/{sp}");
            let is_drv = sp.name().ends_with(".drv");

            if is_drv {
                // Derivation targets require building unless resolved elsewhere.
                will_build.push(full_path);
                continue;
            }

            if self.is_locally_valid(&sp).await? {
                continue;
            }

            if let Some((dl, nar)) = self.probe_substituter_narinfo(&sp).await {
                will_substitute.push(full_path);
                download_size = download_size.saturating_add(dl);
                nar_size = nar_size.saturating_add(nar);
            } else {
                unknown.push(full_path);
            }
        }

        Ok(Response::new(QueryMissingReply {
            will_build,
            will_substitute,
            unknown,
            download_size,
            nar_size,
        }))
    }

    async fn get_build_log(
        &self,
        request: Request<GetBuildLogRequest>,
    ) -> Result<Response<Self::GetBuildLogStream>, Status> {
        self.authorize_request(request.metadata())?;
        let req = request.into_inner();
        let Some(logs_dir) = &self.config.build_logs_dir else {
            return Err(Status::unimplemented("build logs are not configured on this store"));
        };

        let sp = self.parse_requested_store_path(&req.drv_path)?;
        let base_name = sp.to_string();
        let plain_bytes = read_build_log_plain(logs_dir, &base_name).await?;

        let compressed =
            tokio::task::spawn_blocking(move || zstd::stream::encode_all(Cursor::new(plain_bytes), DEFAULT_ZSTD_LEVEL))
                .await
                .map_err(|err| Status::internal(format!("zstd log compression task panicked: {err}")))?
                .map_err(|err| Status::internal(format!("zstd log compression failed: {err}")))?;

        let (tx, rx) = mpsc::channel::<Result<GetBuildLogChunk, Status>>(8);
        tokio::spawn(async move {
            if compressed.is_empty() {
                return;
            }
            for chunk in compressed.chunks(BUILD_LOG_CHUNK_BYTES) {
                if tx.send(Ok(GetBuildLogChunk { data: chunk.to_vec() })).await.is_err() {
                    break;
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn build_derivation(
        &self,
        request: Request<BuildDerivationRequest>,
    ) -> Result<Response<Self::BuildDerivationStream>, Status> {
        self.authorize_request(request.metadata())?;
        let req = request.into_inner();
        let sp = self.parse_requested_store_path(&req.drv_path)?;
        if !sp.name().ends_with(".drv") {
            return Err(Status::invalid_argument(format!("BuildDerivation drv_path '{sp}' must end with '.drv'")));
        }
        let parsed_drv = parse_basic_derivation(&req.drv)
            .map_err(|err| Status::invalid_argument(format!("invalid BasicDerivation wire payload for {sp}: {err}")))?;

        let Some(hook) = &self.build_hook else {
            return Err(Status::unimplemented("no BuildDerivationHook attached to Mantle NixRemote gRPC server"));
        };

        let hook_req = BuildDerivationHookRequest {
            drv_path: sp.to_string(),
            drv_wire_bytes: req.drv,
            parsed_drv,
            build_mode: req.build_mode,
            protocol: req.protocol,
            assign_id: req.assign_id,
            build_timeout: req.build_timeout,
            max_silent_time: req.max_silent_time,
        };
        let hook_out = hook.build_derivation(hook_req).await?;

        let mut result_bytes = Vec::new();
        encode_build_result(&mut result_bytes, &hook_out.result)
            .map_err(|err| Status::internal(format!("encoding BuildResult wire bytes: {err}")))?;

        let mut encoded_outputs = Vec::with_capacity(hook_out.outputs.len());
        for (out_base, wire_info) in &hook_out.outputs {
            let mut info_bytes = Vec::new();
            encode_unkeyed_valid_path_info(&mut info_bytes, wire_info)
                .map_err(|err| Status::internal(format!("encoding output PathInfo for {out_base}: {err}")))?;
            encoded_outputs.push(ProtoPathInfo {
                path: out_base.clone(),
                info: info_bytes,
            });
        }

        let (tx, rx) = mpsc::channel::<Result<BuildDerivationChunk, Status>>(16);
        tokio::spawn(async move {
            for phase in hook_out.phases {
                if tx
                    .send(Ok(BuildDerivationChunk {
                        event: Some(build_derivation_chunk::Event::Phase(phase)),
                    }))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            for line in hook_out.log_lines {
                if tx
                    .send(Ok(BuildDerivationChunk {
                        event: Some(build_derivation_chunk::Event::LogLine(line)),
                    }))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            let _ = tx
                .send(Ok(BuildDerivationChunk {
                    event: Some(build_derivation_chunk::Event::Done(BuildDerivationDone {
                        result: result_bytes,
                        outputs: encoded_outputs,
                    })),
                }))
                .await;
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

#[tonic::async_trait]
impl Scheduler for NixRemoteService {
    type ScheduleStream = Pin<Box<dyn Stream<Item = Result<SchedMsgs, Status>> + Send + 'static>>;
    type WorkerSessionStream = Pin<Box<dyn Stream<Item = Result<SchedCmds, Status>> + Send + 'static>>;

    async fn schedule(
        &self,
        request: Request<Streaming<ClientMsgs>>,
    ) -> Result<Response<Self::ScheduleStream>, Status> {
        self.authorize_request(request.metadata())?;
        let mut incoming = request.into_inner();
        let advertise_addr = self.advertise_addr.clone();
        let next_assign_id = Arc::clone(&self.next_assign_id);
        let (tx, rx) = mpsc::channel::<Result<SchedMsgs, Status>>(32);

        tokio::spawn(async move {
            while let Some(batch_res) = incoming.next().await {
                let batch = match batch_res {
                    Ok(batch) => batch,
                    Err(_) => break,
                };
                let mut out = Vec::with_capacity(batch.msgs.len());
                for msg in batch.msgs {
                    match msg.msg {
                        Some(client_msg::Msg::Want(want)) => {
                            let assign_id = next_assign_id.fetch_add(1, Ordering::Relaxed);
                            out.push(SchedMsg {
                                msg: Some(sched_msg::Msg::Assigned(Assigned {
                                    drv_path: want.drv_path,
                                    worker_addr: advertise_addr.clone(),
                                    assign_id,
                                    worker_system: want.system,
                                })),
                            });
                        }
                        Some(client_msg::Msg::Cancel(_)) | None => {}
                    }
                }
                if !out.is_empty() && tx.send(Ok(SchedMsgs { msgs: out })).await.is_err() {
                    break;
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn worker_session(
        &self,
        request: Request<Streaming<WorkerMsgs>>,
    ) -> Result<Response<Self::WorkerSessionStream>, Status> {
        self.authorize_request(request.metadata())?;
        Err(Status::unimplemented("WorkerSession is not implemented on standalone Mantle gRPC store"))
    }
}

/// Bind a [`TcpListener`] at `bind_addr` and start a background `nix.remote.NixRemote` gRPC server
/// backed by `store`.
pub async fn start_nix_grpc_server(
    store: StoreHandle,
    config: NixGrpcServerConfig,
    bind_addr: SocketAddr,
) -> Result<NixGrpcServerHandle, Error> {
    start_nix_grpc_server_inner(Arc::new(store), config, bind_addr, None, NixGrpcSecurityPolicy::default()).await
}

/// Bind a [`TcpListener`] at `bind_addr` and start a background `nix.remote.NixRemote` gRPC server
/// with an attached [`BuildDerivationHook`].
pub async fn start_nix_grpc_server_with_hook(
    store: Arc<StoreHandle>,
    config: NixGrpcServerConfig,
    bind_addr: SocketAddr,
    build_hook: Arc<dyn BuildDerivationHook>,
) -> Result<NixGrpcServerHandle, Error> {
    start_nix_grpc_server_inner(store, config, bind_addr, Some(build_hook), NixGrpcSecurityPolicy::default()).await
}

/// Bind a [`TcpListener`] at `bind_addr` and start a background `nix.remote.NixRemote` gRPC server
/// with explicit [`NixGrpcSecurityPolicy`] (e.g. bearer token auth for non-loopback binds).
pub async fn start_nix_grpc_server_with_policy(
    store: Arc<StoreHandle>,
    config: NixGrpcServerConfig,
    bind_addr: SocketAddr,
    build_hook: Option<Arc<dyn BuildDerivationHook>>,
    security: NixGrpcSecurityPolicy,
) -> Result<NixGrpcServerHandle, Error> {
    start_nix_grpc_server_inner(store, config, bind_addr, build_hook, security).await
}

async fn start_nix_grpc_server_inner(
    store: Arc<StoreHandle>,
    config: NixGrpcServerConfig,
    bind_addr: SocketAddr,
    build_hook: Option<Arc<dyn BuildDerivationHook>>,
    security: NixGrpcSecurityPolicy,
) -> Result<NixGrpcServerHandle, Error> {
    if config.store_dir.is_empty() || !config.store_dir.starts_with('/') {
        return Err(Error::Store(format!(
            "nix gRPC server store_dir must be an absolute path, got {:?}",
            config.store_dir
        )));
    }
    let has_bearer_auth = security.bearer_token.as_deref().map(str::trim).is_some_and(|token| !token.is_empty());
    if !bind_addr.ip().is_loopback() && !has_bearer_auth {
        return Err(Error::Store(format!(
            "refusing to bind nix gRPC server on non-loopback address {bind_addr} without bearer token authentication configured"
        )));
    }

    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|err| Error::Store(format!("binding nix gRPC server on {bind_addr}: {err}")))?;
    let addr = listener
        .local_addr()
        .map_err(|err| Error::Store(format!("reading bound nix gRPC server address: {err}")))?;

    let mut service = NixRemoteService::new(store, config)
        .with_security_policy(security)
        .with_advertise_addr(addr.to_string());
    if let Some(hook) = build_hook {
        service = service.with_build_hook(hook);
    }

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let incoming = TcpListenerStream::new(listener);
    let task = tokio::spawn(async move {
        Server::builder()
            .add_service(service.clone().into_server())
            .add_service(service.into_scheduler_server())
            .serve_with_incoming_shutdown(incoming, async move {
                let _ = shutdown_rx.await;
            })
            .await
            .map_err(|err| Error::Store(format!("nix gRPC server error: {err}")))
    });

    Ok(NixGrpcServerHandle {
        addr,
        shutdown_tx: Some(shutdown_tx),
        task: Some(task),
    })
}

fn fsync_path_recursive(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.file_type().is_file() {
        fs::File::open(path)?.sync_all()?;
        return Ok(());
    }
    if meta.file_type().is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            fsync_path_recursive(&entry.path())?;
        }
        fs::File::open(path)?.sync_all()?;
    }
    Ok(())
}

async fn materialize_grpc_node_atomically(
    host_root: &Path,
    basename: &str,
    node: &snix_castore::Node,
    blob_service: &Arc<dyn snix_castore::blobservice::BlobService>,
    directory_service: &Arc<dyn snix_castore::directoryservice::DirectoryService>,
    allow_replace: bool,
) -> Result<(), Error> {
    let dest = host_root.join(basename);
    let seq = GRPC_STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_path = host_root.join(format!(".{basename}.mantle-grpc-tmp-{}-{seq}", std::process::id()));
    let staging_str = staging_path
        .to_str()
        .ok_or_else(|| Error::Export(format!("non-UTF-8 staging path '{}'", staging_path.display())))?;

    if let Err(err) = export_castore_to_disk(node, staging_str, blob_service, directory_service).await {
        let _ = remove_path_any(&staging_path);
        return Err(Error::Export(err));
    }

    let staging_for_sync = staging_path.clone();
    let host_root_for_sync = host_root.to_path_buf();
    let dest_for_rename = dest.clone();
    tokio::task::spawn_blocking(move || -> io::Result<()> {
        fsync_path_recursive(&staging_for_sync)?;
        if allow_replace && fs::symlink_metadata(&dest_for_rename).is_ok() {
            let _ = remove_path_any(&dest_for_rename);
        }
        fs::rename(&staging_for_sync, &dest_for_rename)?;
        fs::File::open(&host_root_for_sync)?.sync_all()?;
        Ok(())
    })
    .await
    .map_err(|err| Error::Export(format!("atomic materialization task panicked: {err}")))?
    .map_err(|err| {
        let _ = remove_path_any(&staging_path);
        Error::Export(format!("atomic materialization of '{}': {err}", dest.display()))
    })?;
    Ok(())
}

// ── Nix protocol 1.16 / 1.37 wire framing helpers ────────────────────────────

fn write_wire_u64(w: &mut dyn Write, value: u64) -> io::Result<()> {
    w.write_all(&value.to_le_bytes())
}

fn write_wire_bytes(w: &mut dyn Write, bytes: &[u8]) -> io::Result<()> {
    write_wire_u64(w, bytes.len() as u64)?;
    w.write_all(bytes)?;
    let rem = bytes.len() % 8;
    if rem != 0 {
        w.write_all(&[0u8; 8][..8 - rem])?;
    }
    Ok(())
}

fn write_wire_str(w: &mut dyn Write, s: &str) -> io::Result<()> {
    write_wire_bytes(w, s.as_bytes())
}

fn write_wire_strs<S: AsRef<str>>(w: &mut dyn Write, items: &[S]) -> io::Result<()> {
    write_wire_u64(w, items.len() as u64)?;
    for item in items {
        write_wire_str(w, item.as_ref())?;
    }
    Ok(())
}

fn read_wire_u64(r: &mut dyn Read) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

fn read_wire_bytes(r: &mut dyn Read, max_len: u64) -> io::Result<Vec<u8>> {
    let len = read_wire_u64(r)?;
    if len > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("wire string length {len} exceeds maximum {max_len}"),
        ));
    }
    let len_usize = usize::try_from(len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "wire string length exceeds address space"))?;
    let mut buf = vec![0u8; len_usize];
    r.read_exact(&mut buf)?;
    let rem = len_usize % 8;
    if rem != 0 {
        let mut pad = [0u8; 8];
        r.read_exact(&mut pad[..8 - rem])?;
        if pad[..8 - rem].iter().any(|&b| b != 0) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "non-zero padding in Nix wire string"));
        }
    }
    Ok(buf)
}

fn read_wire_str(r: &mut dyn Read) -> io::Result<String> {
    let bytes = read_wire_bytes(r, MAX_WIRE_STRING_BYTES)?;
    String::from_utf8(bytes)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, format!("non-UTF-8 wire string: {err}")))
}

fn read_wire_strs(r: &mut dyn Read) -> io::Result<Vec<String>> {
    let count = read_wire_u64(r)?;
    if count > MAX_WIRE_LIST_ITEMS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("wire string list count {count} exceeds maximum {MAX_WIRE_LIST_ITEMS}"),
        ));
    }
    let count_usize = usize::try_from(count)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "wire list count exceeds address space"))?;
    let mut out = Vec::with_capacity(count_usize.min(1024));
    for _ in 0..count_usize {
        out.push(read_wire_str(r)?);
    }
    Ok(out)
}

fn read_wire_bool(r: &mut dyn Read) -> io::Result<bool> {
    match read_wire_u64(r)? {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(io::Error::new(io::ErrorKind::InvalidData, format!("invalid Nix wire bool value {other}"))),
    }
}

/// Encode `UnkeyedValidPathInfo` using Nix worker protocol 1.16 framing.
pub fn encode_unkeyed_valid_path_info(w: &mut dyn Write, info: &WireUnkeyedValidPathInfo) -> io::Result<()> {
    write_wire_str(w, &info.deriver)?;
    write_wire_str(w, &info.nar_hash_hex)?;
    write_wire_strs(w, &info.references)?;
    write_wire_u64(w, info.registration_time)?;
    write_wire_u64(w, info.nar_size)?;
    write_wire_u64(w, u64::from(info.ultimate))?;
    write_wire_strs(w, &info.sigs)?;
    write_wire_str(w, &info.ca)
}

/// Decode `UnkeyedValidPathInfo` from Nix worker protocol 1.16 framing.
pub fn decode_unkeyed_valid_path_info(r: &mut dyn Read) -> io::Result<WireUnkeyedValidPathInfo> {
    let deriver = read_wire_str(r)?;
    let nar_hash_hex = read_wire_str(r)?;
    let references = read_wire_strs(r)?;
    let registration_time = read_wire_u64(r)?;
    let nar_size = read_wire_u64(r)?;
    let ultimate = read_wire_bool(r)?;
    let sigs = read_wire_strs(r)?;
    let ca = read_wire_str(r)?;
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

/// Encode `ValidPathInfo` (`path` followed by protocol-1.16 `UnkeyedValidPathInfo`).
pub fn encode_valid_path_info(w: &mut dyn Write, vpi: &WireValidPathInfo) -> io::Result<()> {
    write_wire_str(w, &vpi.path)?;
    encode_unkeyed_valid_path_info(w, &vpi.info)
}

/// Decode `ValidPathInfo` (`path` followed by protocol-1.16 `UnkeyedValidPathInfo`).
pub fn decode_valid_path_info(r: &mut dyn Read) -> io::Result<WireValidPathInfo> {
    let path = read_wire_str(r)?;
    let info = decode_unkeyed_valid_path_info(r)?;
    Ok(WireValidPathInfo { path, info })
}

/// Encode a `BasicDerivation` into Nix worker protocol wire bytes.
pub fn encode_basic_derivation(w: &mut dyn Write, drv: &WireBasicDerivation) -> io::Result<()> {
    write_wire_u64(w, drv.outputs.len() as u64)?;
    for out in &drv.outputs {
        write_wire_str(w, &out.name)?;
        write_wire_str(w, &out.path)?;
        write_wire_str(w, &out.hash_algo)?;
        write_wire_str(w, &out.hash)?;
    }
    write_wire_strs(w, &drv.input_srcs)?;
    write_wire_str(w, &drv.platform)?;
    write_wire_str(w, &drv.builder)?;
    write_wire_strs(w, &drv.args)?;
    write_wire_u64(w, drv.env.len() as u64)?;
    for (key, value) in &drv.env {
        write_wire_str(w, key)?;
        write_wire_str(w, value)?;
    }
    Ok(())
}

/// Parse a wire-encoded `BasicDerivation` from `BuildDerivationRequest.drv`.
pub fn parse_basic_derivation(bytes: &[u8]) -> io::Result<WireBasicDerivation> {
    let mut r = Cursor::new(bytes);
    let output_count = read_wire_u64(&mut r)?;
    if output_count > MAX_WIRE_LIST_ITEMS {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "BasicDerivation outputs count too large"));
    }
    let mut outputs = Vec::with_capacity(usize::try_from(output_count).unwrap_or(0).min(64));
    for _ in 0..output_count {
        let name = read_wire_str(&mut r)?;
        let path = read_wire_str(&mut r)?;
        let hash_algo = read_wire_str(&mut r)?;
        let hash = read_wire_str(&mut r)?;
        outputs.push(WireBasicDerivationOutput {
            name,
            path,
            hash_algo,
            hash,
        });
    }
    let input_srcs = read_wire_strs(&mut r)?;
    let platform = read_wire_str(&mut r)?;
    let builder = read_wire_str(&mut r)?;
    let args = read_wire_strs(&mut r)?;
    let env_count = read_wire_u64(&mut r)?;
    if env_count > MAX_WIRE_LIST_ITEMS {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "BasicDerivation env count too large"));
    }
    let mut env = BTreeMap::new();
    for _ in 0..env_count {
        let key = read_wire_str(&mut r)?;
        let val = read_wire_str(&mut r)?;
        env.insert(key, val);
    }
    if usize::try_from(r.position()).unwrap_or(bytes.len()) != bytes.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "trailing bytes after BasicDerivation wire payload"));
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

/// Encode a `BuildResult` at protocol 1.37 wire format.
pub fn encode_build_result(w: &mut dyn Write, result: &WireBuildResult) -> io::Result<()> {
    write_wire_u64(w, result.status)?;
    write_wire_str(w, &result.error_msg)?;
    write_wire_u64(w, result.times_built)?;
    write_wire_u64(w, u64::from(result.is_non_deterministic))?;
    write_wire_u64(w, result.start_time)?;
    write_wire_u64(w, result.stop_time)?;
    write_wire_opt_u64(w, result.cpu_user_us)?;
    write_wire_opt_u64(w, result.cpu_system_us)?;
    write_wire_u64(w, result.built_outputs.len() as u64)?;
    for (out_name, out_path) in &result.built_outputs {
        let key = format!("sha256:0000000000000000000000000000000000000000000000000000000000000000!{out_name}");
        let json = serde_json::json!({
            "id": key,
            "outPath": out_path,
        })
        .to_string();
        write_wire_str(w, &key)?;
        write_wire_str(w, &json)?;
    }
    Ok(())
}

/// Decode a `BuildResult` at protocol 1.37 wire format.
pub fn decode_build_result(r: &mut dyn Read) -> io::Result<WireBuildResult> {
    let status = read_wire_u64(r)?;
    let error_msg = read_wire_str(r)?;
    let times_built = read_wire_u64(r)?;
    let is_non_deterministic = read_wire_bool(r)?;
    let start_time = read_wire_u64(r)?;
    let stop_time = read_wire_u64(r)?;
    let cpu_user_us = read_wire_opt_u64(r)?;
    let cpu_system_us = read_wire_opt_u64(r)?;
    let built_count = read_wire_u64(r)?;
    if built_count > MAX_WIRE_LIST_ITEMS {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "BuildResult built_outputs count too large"));
    }
    let mut built_outputs = BTreeMap::new();
    for _ in 0..built_count {
        let key = read_wire_str(r)?;
        let json_text = read_wire_str(r)?;
        let out_name = key.split_once('!').map_or(key.clone(), |(_, name)| name.to_string());
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json_text)
            && let Some(out_path) = val.get("outPath").and_then(serde_json::Value::as_str)
        {
            built_outputs.insert(out_name, out_path.to_string());
        }
    }
    Ok(WireBuildResult {
        status,
        error_msg,
        times_built,
        is_non_deterministic,
        start_time,
        stop_time,
        cpu_user_us,
        cpu_system_us,
        built_outputs,
    })
}

fn write_wire_opt_u64(w: &mut dyn Write, value: Option<u64>) -> io::Result<()> {
    match value {
        Some(v) => {
            write_wire_u64(w, 1)?;
            write_wire_u64(w, v)
        }
        None => write_wire_u64(w, 0),
    }
}

fn read_wire_opt_u64(r: &mut dyn Read) -> io::Result<Option<u64>> {
    match read_wire_u64(r)? {
        0 => Ok(None),
        1 => Ok(Some(read_wire_u64(r)?)),
        other => Err(io::Error::new(io::ErrorKind::InvalidData, format!("invalid Nix wire optional tag {other}"))),
    }
}

// ── PathInfo / Host Store / NAR / Log conversion helpers ─────────────────────

fn wire_info_from_path_info(pi: &PathInfo, store_dir: &str) -> WireUnkeyedValidPathInfo {
    let deriver = pi
        .deriver
        .as_ref()
        .map(|drv| {
            let base = drv.to_string();
            if base.ends_with(".drv") {
                format!("{store_dir}/{base}")
            } else {
                format!("{store_dir}/{base}.drv")
            }
        })
        .unwrap_or_default();

    let mut references: Vec<String> = pi.references.iter().map(|r| format!("{store_dir}/{r}")).collect();
    references.sort();
    references.dedup();

    let sigs = pi.signatures.iter().map(ToString::to_string).collect();
    let ca = pi.ca.as_ref().map(CAHash::to_nix_nixbase32_string).unwrap_or_default();

    WireUnkeyedValidPathInfo {
        deriver,
        nar_hash_hex: data_encoding::HEXLOWER.encode(&pi.nar_sha256),
        references,
        registration_time: 0,
        nar_size: pi.nar_size,
        ultimate: false,
        sigs,
        ca,
    }
}

async fn compute_host_wire_path_info(
    physical_path: PathBuf,
    store_dir: String,
) -> Result<WireUnkeyedValidPathInfo, Status> {
    let obs = crunch_nar::observe_path_blocking(
        physical_path.clone(),
        FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), MAX_HOST_NAR_BYTES),
    )
    .await
    .map_err(|err| Status::internal(format!("hashing host store path '{}': {err}", physical_path.display())))?;

    let nar_hash_hex = data_encoding::HEXLOWER.encode(obs.digest.digest_as_bytes());
    let nar_size = obs.nar_size;

    let references = tokio::task::spawn_blocking(move || scan_host_path_references(&physical_path, &store_dir))
        .await
        .map_err(|err| Status::internal(format!("host reference scan task panicked: {err}")))?;

    Ok(WireUnkeyedValidPathInfo {
        deriver: String::new(),
        nar_hash_hex,
        references,
        registration_time: 0,
        nar_size,
        ultimate: false,
        sigs: Vec::new(),
        ca: String::new(),
    })
}

fn scan_host_path_references(root: &Path, store_dir: &str) -> Vec<String> {
    let prefix = format!("{store_dir}/");
    let mut found = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;

    while let Some(path) = stack.pop() {
        if visited >= MAX_HOST_REFERENCE_SCAN_FILES {
            break;
        }
        visited += 1;
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            if let Ok(target) = fs::read_link(&path) {
                scan_bytes_for_store_paths(target.as_os_str().as_bytes(), &prefix, &mut found);
            }
        } else if ft.is_file() {
            if meta.len() <= MAX_HOST_REFERENCE_SCAN_FILE_BYTES
                && let Ok(bytes) = fs::read(&path)
            {
                scan_bytes_for_store_paths(&bytes, &prefix, &mut found);
            }
        } else if ft.is_dir()
            && let Ok(entries) = fs::read_dir(&path)
        {
            for entry in entries.flatten() {
                stack.push(entry.path());
            }
        }
    }

    found.into_iter().collect()
}

fn scan_bytes_for_store_paths(haystack: &[u8], prefix: &str, out: &mut BTreeSet<String>) {
    let prefix_bytes = prefix.as_bytes();
    if prefix_bytes.is_empty() || haystack.len() < prefix_bytes.len() + NIX_STORE_HASH_LEN + 2 {
        return;
    }
    let mut i = 0usize;
    while i + prefix_bytes.len() + NIX_STORE_HASH_LEN + 2 <= haystack.len() {
        if &haystack[i..i + prefix_bytes.len()] == prefix_bytes {
            let hash_start = i + prefix_bytes.len();
            let hash_end = hash_start + NIX_STORE_HASH_LEN;
            let valid_hash = haystack[hash_start..hash_end]
                .iter()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'z') && !matches!(b, b'e' | b'o' | b't' | b'u'));
            if valid_hash && haystack[hash_end] == b'-' {
                let name_start = hash_end + 1;
                let mut name_end = name_start;
                while name_end < haystack.len()
                    && (haystack[name_end].is_ascii_alphanumeric()
                        || matches!(haystack[name_end], b'+' | b'-' | b'.' | b'_' | b'?' | b'='))
                {
                    name_end += 1;
                }
                if name_end > name_start
                    && let Ok(candidate) = std::str::from_utf8(&haystack[i..name_end])
                {
                    let base = &candidate[prefix.len()..];
                    if StorePath::<String>::from_bytes(base.as_bytes()).is_ok() {
                        out.insert(candidate.to_string());
                    }
                }
                i = name_end;
                continue;
            }
        }
        i += 1;
    }
}

fn encode_filesystem_nar(path: &Path) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let root = nar_writer::open(&mut out)?;
    write_fs_node_to_nar(path, root)?;
    Ok(out)
}

fn write_fs_node_to_nar<W: Write>(path: &Path, node: nar_writer::Node<'_, W>) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(path)?;
        node.symlink(target.as_os_str().as_bytes())
    } else if ft.is_file() {
        let executable = (meta.permissions().mode() & 0o111) != 0;
        let size = meta.len();
        let file = fs::File::open(path)?;
        let mut reader = BufReader::new(file);
        node.file(executable, size, &mut reader)
    } else if ft.is_dir() {
        let mut entries: Vec<(Vec<u8>, PathBuf)> = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            entries.push((entry.file_name().as_bytes().to_vec(), entry.path()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut dir = node.directory()?;
        for (name, child_path) in entries {
            let child_node = dir.entry(&name)?;
            write_fs_node_to_nar(&child_path, child_node)?;
        }
        dir.close()
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsupported filesystem node type at '{}'", path.display()),
        ))
    }
}

fn decompress_zstd_bounded(compressed: &[u8], limit_bytes: usize) -> io::Result<Vec<u8>> {
    let mut decoder = zstd::stream::read::Decoder::new(Cursor::new(compressed))?;
    let mut out = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = decoder.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > limit_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("decompressed zstd payload exceeds limit of {limit_bytes} bytes"),
            ));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn parse_wire_nar_hash_sha256(raw: &str) -> Result<[u8; 32], String> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let bytes = data_encoding::HEXLOWER_PERMISSIVE
            .decode(trimmed.as_bytes())
            .map_err(|err| format!("hex decode failed: {err}"))?;
        let arr: [u8; 32] = bytes.try_into().map_err(|_| "expected 32-byte sha256 digest".to_string())?;
        return Ok(arr);
    }
    let parsed = NixHash::from_str(trimmed, Some(HashAlgo::Sha256))
        .map_err(|err| format!("invalid sha256 nar hash '{trimmed}': {err}"))?;
    match parsed {
        NixHash::Sha256(digest) => Ok(digest),
        other => Err(format!("expected sha256 nar hash, got {other}")),
    }
}

fn parse_wire_ca_hash(raw: &str) -> Result<CAHash, String> {
    CAHash::from_nix_hex_str(raw).ok_or_else(|| format!("unrecognized CA string '{raw}'"))
}

fn parse_wire_deriver_store_path(raw: &str, store_dir: &str) -> Result<StorePath<String>, Status> {
    let base = if let Some(rest) = raw.strip_prefix(store_dir) {
        rest.strip_prefix('/').unwrap_or(raw)
    } else {
        raw
    };
    let normalized = base.strip_suffix(".drv").unwrap_or(base);
    StorePath::from_bytes(normalized.as_bytes())
        .map_err(|err| Status::invalid_argument(format!("invalid deriver path '{raw}': {err}")))
}

fn parse_verifying_keys(keys: &[String]) -> Result<Vec<VerifyingKey>, String> {
    let mut parsed = Vec::with_capacity(keys.len());
    for raw in keys {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key =
            VerifyingKey::parse(trimmed).map_err(|err| format!("invalid trusted public key '{trimmed}': {err}"))?;
        parsed.push(key);
    }
    Ok(parsed)
}

async fn read_build_log_plain(logs_dir: &Path, drv_base: &str) -> Result<Vec<u8>, Status> {
    let mut candidates: Vec<(PathBuf, bool)> = vec![
        (logs_dir.join(format!("{drv_base}.log")), false),
        (logs_dir.join(format!("{drv_base}.bz2")), true),
        (logs_dir.join(format!("{drv_base}.log.bz2")), true),
        (logs_dir.join(drv_base), false),
    ];
    if drv_base.len() > 2 {
        let (prefix, rest) = drv_base.split_at(2);
        candidates.push((logs_dir.join(prefix).join(format!("{rest}.bz2")), true));
        candidates.push((logs_dir.join(prefix).join(format!("{rest}.log")), false));
        candidates.push((logs_dir.join(prefix).join(rest), false));
    }

    for (path, is_bz2) in candidates {
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) if m.is_file() => m,
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(Status::internal(format!("stating build log '{}': {err}", path.display())));
            }
        };
        if meta.len() > MAX_BUILD_LOG_BYTES {
            return Err(Status::resource_exhausted(format!(
                "build log '{}' exceeds limit of {MAX_BUILD_LOG_BYTES} bytes",
                path.display()
            )));
        }
        let raw = tokio::fs::read(&path)
            .await
            .map_err(|err| Status::internal(format!("reading build log '{}': {err}", path.display())))?;
        if !is_bz2 {
            return Ok(raw);
        }
        let mut decoder = BzDecoder::new(tokio::io::BufReader::new(Cursor::new(raw)));
        let mut plain = Vec::new();
        let mut limited = (&mut decoder).take(MAX_BUILD_LOG_BYTES.saturating_add(1));
        limited
            .read_to_end(&mut plain)
            .await
            .map_err(|err| Status::data_loss(format!("corrupt .bz2 build log '{}': {err}", path.display())))?;
        if (plain.len() as u64) > MAX_BUILD_LOG_BYTES {
            return Err(Status::resource_exhausted(format!(
                "decompressed build log '{}' exceeds limit of {MAX_BUILD_LOG_BYTES} bytes",
                path.display()
            )));
        }
        return Ok(plain);
    }

    Err(Status::not_found(format!("no build log found for '{drv_base}'")))
}

pub(crate) fn dir_is_writable(dir: &Path) -> bool {
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
    if !dir.is_dir() {
        return false;
    }
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".mantle-write-probe-{}-{seq}", std::process::id()));
    match fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn relax_tree_permissions_for_removal(root: &Path) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let mut perms = meta.permissions();
        let mode = perms.mode();
        let desired = if meta.file_type().is_dir() {
            mode | 0o700
        } else {
            mode | 0o600
        };
        if desired != mode {
            perms.set_mode(desired);
            let _ = fs::set_permissions(&path, perms);
        }
        if meta.file_type().is_dir()
            && let Ok(entries) = fs::read_dir(&path)
        {
            for entry in entries.flatten() {
                stack.push(entry.path());
            }
        }
    }
}

fn remove_path_any(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_dir() {
        relax_tree_permissions_for_removal(path);
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use bzip2::Compression as BzCompression;
    use bzip2::write::BzEncoder;
    use nix_compat::narinfo::SigningKey;
    use proto::nix_remote_client::NixRemoteClient;
    use snix_castore::B3Digest;
    use snix_castore::Directory;
    use snix_castore::Node;
    use snix_castore::PathComponent;
    use tokio::io::AsyncWriteExt;
    use zstd::stream::raw::Decoder as RawZstdDecoder;
    use zstd::stream::raw::InBuffer;
    use zstd::stream::raw::Operation as _;
    use zstd::stream::raw::OutBuffer;

    use super::*;
    use crate::StoreBackend;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;
    use crate::source_admission::TestSourceAdmission;

    async fn connect_test_client(url: String) -> NixRemoteClient<tonic::transport::Channel> {
        let channel = tonic::transport::Endpoint::from_shared(url).unwrap().connect().await.unwrap();
        NixRemoteClient::new(channel)
    }

    async fn open_test_store(dir: &Path, store_dir: &str) -> StoreHandle {
        let state_dir = dir.join("state");
        let output_dir = dir.join("output");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&output_dir).unwrap();
        StoreHandle::open(StoreConfig {
            backend: StoreBackend::Snix,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: store_dir.to_string(),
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
        let nar_sha256: [u8; 32] = Sha256::digest(&nar).into();
        let nar_size = nar.len() as u64;
        let store_path = make_store_path(name, seed);

        let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let signing_key = SigningKey::new("test-cache-1".to_string(), key);
        let mut pi = PathInfo {
            store_path: store_path.clone(),
            node,
            references,
            nar_size,
            nar_sha256,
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

    async fn put_directory_path(store: &StoreHandle, name: &str, seed: u8) -> PathInfo {
        let bin_content = b"#!/bin/sh\necho mantle-grpc\n";
        let bin_digest = ingest_blob(store, bin_content).await;
        let readme_content = b"hello grpc store\n";
        let readme_digest = ingest_blob(store, readme_content).await;

        let bin_dir = Directory::try_from_iter([(PathComponent::try_from("run").unwrap(), Node::File {
            digest: bin_digest,
            size: bin_content.len() as u64,
            executable: true,
        })])
        .unwrap();
        let bin_dir_size = bin_dir.size();
        let bin_dir_digest = store.directory_service().put(bin_dir).await.unwrap();

        let root_dir = Directory::try_from_iter([
            (PathComponent::try_from("bin").unwrap(), Node::Directory {
                digest: bin_dir_digest,
                size: bin_dir_size,
            }),
            (PathComponent::try_from("README.txt").unwrap(), Node::File {
                digest: readme_digest,
                size: readme_content.len() as u64,
                executable: false,
            }),
        ])
        .unwrap();
        let root_size = root_dir.size();
        let root_digest = store.directory_service().put(root_dir).await.unwrap();
        let node = Node::Directory {
            digest: root_digest,
            size: root_size,
        };
        let mut nar = Vec::new();
        store.render_nar(&node, &mut nar).await.unwrap();
        let nar_sha256: [u8; 32] = Sha256::digest(&nar).into();
        let nar_size = nar.len() as u64;
        let pi = PathInfo {
            store_path: make_store_path(name, seed),
            node,
            references: Vec::new(),
            nar_size,
            nar_sha256,
            signatures: Vec::new(),
            deriver: None,
            ca: Some(CAHash::Nar(NixHash::Sha256(nar_sha256))),
        };
        store.pathinfo_service().put(pi.clone()).await.unwrap();
        pi
    }

    #[tokio::test]
    async fn loopback_store_info_query_valid_and_query_path_infos_wire_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(tmp.path(), "/nix/store").await;
        let dep = put_file_path(&store, "dep-1.0", 0x11, b"dep-body", vec![], None).await;
        let drv = make_store_path("app-1.0", 0x22);
        let app =
            put_file_path(&store, "app-1.0", 0x33, b"app-body", vec![dep.store_path.clone()], Some(drv.clone())).await;
        let missing = make_store_path("missing-1.0", 0x44);

        let config = NixGrpcServerConfig {
            trusted: true,
            ..NixGrpcServerConfig::for_store(&store)
        };
        let handle = start_nix_grpc_server(store, config, SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let mut client = connect_test_client(handle.http_url()).await;

        // StoreInfo
        let info_reply = client.store_info(StoreInfoRequest {}).await.unwrap().into_inner();
        assert_eq!(info_reply.trusted, Some(true));

        // QueryValidPaths
        let valid_reply = client
            .query_valid_paths(QueryValidPathsRequest {
                paths: vec![
                    app.store_path.to_string(),
                    missing.to_string(),
                    dep.store_path.to_string(),
                ],
                substitute: false,
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(valid_reply.paths, vec![app.store_path.to_string(), dep.store_path.to_string()]);

        // QueryPathInfos — verify exact protocol-1.16 wire decoding and omission of unknown paths
        let infos_reply = client
            .query_path_infos(QueryPathInfosRequest {
                paths: vec![app.store_path.to_string(), missing.to_string()],
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(infos_reply.infos.len(), 1);
        assert_eq!(infos_reply.infos[0].path, app.store_path.to_string());

        let mut cursor = Cursor::new(infos_reply.infos[0].info.as_slice());
        let decoded = decode_unkeyed_valid_path_info(&mut cursor).unwrap();
        assert_eq!(cursor.position() as usize, infos_reply.infos[0].info.len());
        assert_eq!(decoded.deriver, format!("/nix/store/{drv}.drv"));
        assert_eq!(decoded.nar_hash_hex, data_encoding::HEXLOWER.encode(&app.nar_sha256));
        assert_eq!(decoded.references, vec![format!("/nix/store/{}", dep.store_path)]);
        assert_eq!(decoded.registration_time, 0);
        assert_eq!(decoded.nar_size, app.nar_size);
        assert!(!decoded.ultimate);
        assert_eq!(decoded.sigs.len(), 1);
        assert!(decoded.sigs[0].starts_with("test-cache-1:"));
        assert_eq!(decoded.ca, "");

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_fetch_nars_zstd_frame_flush_and_crunch_nar_exact_parity() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(tmp.path(), "/nix/store").await;
        let dir_pi = put_directory_path(&store, "tool-1.0", 0x55).await;

        // Also seed a host_store_root fallback path that is NOT in StoreHandle.
        let host_root = tmp.path().join("host-store");
        let host_sp = make_store_path("host-only-1.0", 0x66);
        let host_entry = host_root.join(host_sp.to_string());
        fs::create_dir_all(host_entry.join("sub")).unwrap();
        fs::write(host_entry.join("sub").join("data.txt"), b"from-host-store\n").unwrap();
        let host_obs = crunch_nar::observe_path(
            &host_entry,
            FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), MAX_HOST_NAR_BYTES),
        )
        .unwrap();

        let mut expected_store_nar = Vec::new();
        store.render_nar(&dir_pi.node, &mut expected_store_nar).await.unwrap();

        let config = NixGrpcServerConfig {
            host_store_root: Some(host_root),
            ..NixGrpcServerConfig::for_store(&store)
        };
        let handle = start_nix_grpc_server(store, config, SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let mut client = connect_test_client(handle.http_url()).await;

        // Host fallback path should also appear in QueryPathInfos with crunch_nar parity!
        let host_info_reply = client
            .query_path_infos(QueryPathInfosRequest {
                paths: vec![host_sp.to_string()],
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(host_info_reply.infos.len(), 1);
        let host_wire = decode_unkeyed_valid_path_info(&mut Cursor::new(&host_info_reply.infos[0].info)).unwrap();
        assert_eq!(host_wire.nar_size, host_obs.nar_size);
        assert_eq!(host_wire.nar_hash_hex, data_encoding::HEXLOWER.encode(host_obs.digest.digest_as_bytes()));

        // FetchNars for BOTH paths in a single shared zstd stream, decoding frame-by-frame
        // exactly as numtide/iets NarDecoder does!
        let mut stream = client
            .fetch_nars(FetchNarsRequest {
                paths: vec![dir_pi.store_path.to_string(), host_sp.to_string()],
            })
            .await
            .unwrap()
            .into_inner();

        let mut raw_dec = RawZstdDecoder::new().unwrap();
        let mut scratch = vec![0u8; 64 * 1024];
        let mut decoded_nars = [Vec::new(), Vec::new()];
        let mut eof_seen = [false, false];

        while let Some(frame) = stream.next().await {
            let frame = frame.unwrap();
            let idx = frame.path_index as usize;
            assert!(idx < 2);
            let mut in_buf = InBuffer::around(&frame.data);
            loop {
                let mut out_buf = OutBuffer::around(&mut scratch[..]);
                raw_dec.run(&mut in_buf, &mut out_buf).unwrap();
                let n = out_buf.pos();
                if n > 0 {
                    decoded_nars[idx].extend_from_slice(&scratch[..n]);
                }
                if in_buf.pos() == frame.data.len() && n < scratch.len() {
                    break;
                }
            }
            if frame.eof {
                eof_seen[idx] = true;
            }
        }

        assert_eq!(eof_seen, [true, true]);
        assert_eq!(decoded_nars[0], expected_store_nar);
        assert_eq!(decoded_nars[1].len() as u64, host_obs.nar_size);
        assert_eq!(crunch_nar::digest_bytes(&decoded_nars[1], HashAlgo::Sha256), host_obs.digest);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_add_multiple_to_store_imports_and_serves_path() {
        let tmp = tempfile::tempdir().unwrap();
        let src_store = open_test_store(&tmp.path().join("src"), "/nix/store").await;
        let dst_store = open_test_store(&tmp.path().join("dst"), "/nix/store").await;
        let (signing_key, verifying_key) = nix_compat::narinfo::parse_keypair(
            "cache.example.com-1:cCta2MEsRNuYCgWYyeRXLyfoFpKhQJKn8gLMeXWAb7vIpRKKo/3JoxJ24OYa3DxT2JVV38KjK/1ywHWuMe2JEw==",
        )
        .unwrap();
        let mut uploaded =
            put_file_path(&src_store, "uploaded-1.0", 0x77, b"uploaded-nar-payload\n", vec![], None).await;
        let sp_ref = uploaded.store_path.as_ref();
        let ref_refs: Vec<_> = uploaded.references.iter().map(StorePath::as_ref).collect();
        let fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &sp_ref,
            &uploaded.nar_sha256,
            uploaded.nar_size,
            ref_refs.iter(),
            "/nix/store",
        );
        uploaded.signatures = vec![signing_key.sign(fp.as_bytes()).to_owned()];

        let mut nar_bytes = Vec::new();
        src_store.render_nar(&uploaded.node, &mut nar_bytes).await.unwrap();

        let config = NixGrpcServerConfig {
            trusted_public_keys: vec![verifying_key.to_string()],
            ..NixGrpcServerConfig::default()
        };
        let handle = start_nix_grpc_server(dst_store, config, SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let mut client = connect_test_client(handle.http_url()).await;

        // Confirm missing before upload.
        let before = client
            .query_valid_paths(QueryValidPathsRequest {
                paths: vec![uploaded.store_path.to_string()],
                substitute: false,
            })
            .await
            .unwrap()
            .into_inner();
        assert!(before.paths.is_empty());

        // Build zstd-compressed AddMultipleToStore body (count = 1, ValidPathInfo, raw NAR).
        let mut payload = Vec::new();
        write_wire_u64(&mut payload, 1).unwrap();
        let vpi = WireValidPathInfo {
            path: format!("/nix/store/{}", uploaded.store_path),
            info: wire_info_from_path_info(&uploaded, "/nix/store"),
        };
        encode_valid_path_info(&mut payload, &vpi).unwrap();
        payload.extend_from_slice(&nar_bytes);
        let compressed = zstd::stream::encode_all(Cursor::new(payload), 1).unwrap();

        // Stream in 3 chunks (first header-only chunk, matching iets ChunkShip!).
        let mid = compressed.len() / 2;
        let chunks = vec![
            AddMultipleChunk {
                repair: false,
                check_sigs: true,
                data: Vec::new(),
            },
            AddMultipleChunk {
                repair: false,
                check_sigs: true,
                data: compressed[..mid].to_vec(),
            },
            AddMultipleChunk {
                repair: false,
                check_sigs: true,
                data: compressed[mid..].to_vec(),
            },
        ];
        client.add_multiple_to_store(tokio_stream::iter(chunks)).await.unwrap();

        // Confirm hit in QueryValidPaths + QueryPathInfos!
        let after = client
            .query_valid_paths(QueryValidPathsRequest {
                paths: vec![uploaded.store_path.to_string()],
                substitute: false,
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(after.paths, vec![uploaded.store_path.to_string()]);

        let infos = client
            .query_path_infos(QueryPathInfosRequest {
                paths: vec![uploaded.store_path.to_string()],
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(infos.infos.len(), 1);
        let decoded = decode_unkeyed_valid_path_info(&mut Cursor::new(&infos.infos[0].info)).unwrap();
        assert_eq!(decoded.nar_size, uploaded.nar_size);
        assert_eq!(decoded.nar_hash_hex, data_encoding::HEXLOWER.encode(&uploaded.nar_sha256));

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_query_missing_get_build_log_and_build_derivation_hook() {
        struct StubBuildHook {
            out_path: String,
            out_wire: WireUnkeyedValidPathInfo,
        }

        #[async_trait::async_trait]
        impl BuildDerivationHook for StubBuildHook {
            async fn build_derivation(
                &self,
                request: BuildDerivationHookRequest,
            ) -> Result<BuildDerivationHookOutput, Status> {
                assert_eq!(request.parsed_drv.platform, "x86_64-linux");
                let mut built_outputs = BTreeMap::new();
                built_outputs.insert("out".to_string(), format!("/nix/store/{}", self.out_path));
                Ok(BuildDerivationHookOutput {
                    phases: vec!["buildPhase".to_string()],
                    log_lines: vec![b"compiling stub\n".to_vec()],
                    result: WireBuildResult {
                        status: 0,
                        error_msg: String::new(),
                        times_built: 1,
                        is_non_deterministic: false,
                        start_time: 100,
                        stop_time: 105,
                        cpu_user_us: Some(5000),
                        cpu_system_us: None,
                        built_outputs,
                    },
                    outputs: vec![(self.out_path.clone(), self.out_wire.clone())],
                })
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(tmp.path(), "/nix/store").await;
        let present = put_file_path(&store, "present-1.0", 0x81, b"already-here", vec![], None).await;
        let unknown_sp = make_store_path("absent-1.0", 0x82);
        let drv_sp = make_store_path("buildme-1.0.drv", 0x83);
        let bz_drv_sp = make_store_path("bzbuild-1.0.drv", 0x84);
        let missing_log_drv = make_store_path("nolog-1.0.drv", 0x85);

        let logs_dir = tmp.path().join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        fs::write(logs_dir.join(format!("{drv_sp}.log")), b"plain build log line 1\n").unwrap();

        let mut bz_enc = BzEncoder::new(Vec::new(), BzCompression::default());
        bz_enc.write_all(b"bzip2 build log line 1\n").unwrap();
        let bz_bytes = bz_enc.finish().unwrap();
        fs::write(logs_dir.join(format!("{bz_drv_sp}.bz2")), bz_bytes).unwrap();

        let config = NixGrpcServerConfig {
            build_logs_dir: Some(logs_dir),
            ..NixGrpcServerConfig::for_store(&store)
        };
        let hook = Arc::new(StubBuildHook {
            out_path: present.store_path.to_string(),
            out_wire: wire_info_from_path_info(&present, "/nix/store"),
        });
        let handle =
            start_nix_grpc_server_with_hook(Arc::new(store), config, SocketAddr::from(([127, 0, 0, 1], 0)), hook)
                .await
                .unwrap();
        let mut client = connect_test_client(handle.http_url()).await;

        // QueryMissing
        let missing_reply = client
            .query_missing(QueryMissingRequest {
                targets: vec![
                    format!("/nix/store/{}", present.store_path),
                    format!("/nix/store/{unknown_sp}"),
                    format!("/nix/store/{drv_sp}!out"),
                ],
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(missing_reply.will_build, vec![format!("/nix/store/{drv_sp}")]);
        assert!(missing_reply.will_substitute.is_empty());
        assert_eq!(missing_reply.unknown, vec![format!("/nix/store/{unknown_sp}")]);

        // GetBuildLog (plain .log)
        let mut log_stream = client
            .get_build_log(GetBuildLogRequest {
                drv_path: drv_sp.to_string(),
            })
            .await
            .unwrap()
            .into_inner();
        let mut zstd_bytes = Vec::new();
        while let Some(chunk) = log_stream.next().await {
            zstd_bytes.extend_from_slice(&chunk.unwrap().data);
        }
        assert_eq!(zstd::stream::decode_all(Cursor::new(zstd_bytes)).unwrap(), b"plain build log line 1\n");

        // GetBuildLog (.bz2)
        let mut bz_stream = client
            .get_build_log(GetBuildLogRequest {
                drv_path: bz_drv_sp.to_string(),
            })
            .await
            .unwrap()
            .into_inner();
        let mut bz_zstd = Vec::new();
        while let Some(chunk) = bz_stream.next().await {
            bz_zstd.extend_from_slice(&chunk.unwrap().data);
        }
        assert_eq!(zstd::stream::decode_all(Cursor::new(bz_zstd)).unwrap(), b"bzip2 build log line 1\n");

        // GetBuildLog (missing -> NOT_FOUND)
        let err = client
            .get_build_log(GetBuildLogRequest {
                drv_path: missing_log_drv.to_string(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);

        // BuildDerivation with attached hook
        let mut drv_wire = Vec::new();
        encode_basic_derivation(&mut drv_wire, &WireBasicDerivation {
            outputs: vec![WireBasicDerivationOutput {
                name: "out".to_string(),
                path: format!("/nix/store/{}", present.store_path),
                hash_algo: String::new(),
                hash: String::new(),
            }],
            input_srcs: vec![],
            platform: "x86_64-linux".to_string(),
            builder: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "true".to_string()],
            env: BTreeMap::from([("name".to_string(), "buildme-1.0".to_string())]),
        })
        .unwrap();

        let mut build_stream = client
            .build_derivation(BuildDerivationRequest {
                drv_path: drv_sp.to_string(),
                drv: drv_wire,
                build_mode: 0,
                protocol: (1 << 8) | 37,
                assign_id: 42,
                build_timeout: 0,
                max_silent_time: 0,
            })
            .await
            .unwrap()
            .into_inner();

        let mut phases = Vec::new();
        let mut logs = Vec::new();
        let mut done = None;
        while let Some(chunk) = build_stream.next().await {
            match chunk.unwrap().event {
                Some(build_derivation_chunk::Event::Phase(p)) => phases.push(p),
                Some(build_derivation_chunk::Event::LogLine(l)) => logs.push(l),
                Some(build_derivation_chunk::Event::Done(d)) => done = Some(d),
                None => {}
            }
        }
        assert_eq!(phases, vec!["buildPhase"]);
        assert_eq!(logs, vec![b"compiling stub\n".to_vec()]);
        let done = done.expect("BuildDerivation must emit Done event");
        let decoded_result = decode_build_result(&mut Cursor::new(&done.result)).unwrap();
        assert_eq!(decoded_result.status, 0);
        assert_eq!(decoded_result.times_built, 1);
        assert_eq!(decoded_result.cpu_user_us, Some(5000));
        assert_eq!(
            decoded_result.built_outputs.get("out").map(String::as_str),
            Some(format!("/nix/store/{}", present.store_path).as_str())
        );
        assert_eq!(done.outputs.len(), 1);
        assert_eq!(done.outputs[0].path, present.store_path.to_string());

        // Connect returns UNIMPLEMENTED cleanly.
        let connect_err = client.connect(tokio_stream::iter(Vec::<Chunk>::new())).await.unwrap_err();
        assert_eq!(connect_err.code(), tonic::Code::Unimplemented);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_build_derivation_without_hook_returns_unimplemented() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(tmp.path(), "/nix/store").await;
        let drv_sp = make_store_path("nohook-1.0.drv", 0x91);

        let handle =
            start_nix_grpc_server(store, NixGrpcServerConfig::default(), SocketAddr::from(([127, 0, 0, 1], 0)))
                .await
                .unwrap();
        let mut client = connect_test_client(handle.http_url()).await;

        let mut drv_wire = Vec::new();
        encode_basic_derivation(&mut drv_wire, &WireBasicDerivation {
            outputs: vec![],
            input_srcs: vec![],
            platform: "x86_64-linux".to_string(),
            builder: "/bin/sh".to_string(),
            args: vec![],
            env: BTreeMap::new(),
        })
        .unwrap();

        let err = client
            .build_derivation(BuildDerivationRequest {
                drv_path: drv_sp.to_string(),
                drv: drv_wire,
                build_mode: 0,
                protocol: (1 << 8) | 37,
                assign_id: 1,
                build_timeout: 0,
                max_silent_time: 0,
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unimplemented);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_query_missing_and_query_valid_paths_substitute_from_cache_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let src_store = open_test_store(&tmp.path().join("src"), "/nix/store").await;
        let dst_store = open_test_store(&tmp.path().join("dst"), "/nix/store").await;
        let (signing_key, verifying_key) = nix_compat::narinfo::parse_keypair(
            "cache.example.com-1:cCta2MEsRNuYCgWYyeRXLyfoFpKhQJKn8gLMeXWAb7vIpRKKo/3JoxJ24OYa3DxT2JVV38KjK/1ywHWuMe2JEw==",
        )
        .unwrap();
        let mut cached = put_file_path(&src_store, "cached-1.0", 0x99, b"substitutable-content\n", vec![], None).await;
        let sp_ref = cached.store_path.as_ref();
        let ref_refs: Vec<_> = cached.references.iter().map(StorePath::as_ref).collect();
        let fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &sp_ref,
            &cached.nar_sha256,
            cached.nar_size,
            ref_refs.iter(),
            "/nix/store",
        );
        cached.signatures = vec![signing_key.sign(fp.as_bytes()).to_owned()];

        let cache_dir = tmp.path().join("cache");
        fs::create_dir_all(&cache_dir).unwrap();
        crate::export_paths_to_cache_dir(&src_store, std::slice::from_ref(&cached), &cache_dir, &crate::PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let config = NixGrpcServerConfig {
            substituters: vec![cache_dir.to_string_lossy().into_owned()],
            trusted_public_keys: vec![verifying_key.to_string()],
            ..NixGrpcServerConfig::for_store(&dst_store)
        };
        let handle = start_nix_grpc_server(dst_store, config, SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let mut client = connect_test_client(handle.http_url()).await;

        // QueryMissing detects path in substituter before substitution.
        let missing = client
            .query_missing(QueryMissingRequest {
                targets: vec![format!("/nix/store/{}", cached.store_path)],
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(missing.will_substitute, vec![format!("/nix/store/{}", cached.store_path)]);
        assert!(missing.unknown.is_empty());
        assert_eq!(missing.nar_size, cached.nar_size);
        assert!(missing.download_size > 0);

        // QueryValidPaths with substitute=false misses.
        let no_sub = client
            .query_valid_paths(QueryValidPathsRequest {
                paths: vec![cached.store_path.to_string()],
                substitute: false,
            })
            .await
            .unwrap()
            .into_inner();
        assert!(no_sub.paths.is_empty());

        // QueryValidPaths with substitute=true pulls from cache dir and reports valid.
        let with_sub = client
            .query_valid_paths(QueryValidPathsRequest {
                paths: vec![cached.store_path.to_string()],
                substitute: true,
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(with_sub.paths, vec![cached.store_path.to_string()]);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_substitution_fails_closed_when_trusted_public_keys_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let src_store = open_test_store(&tmp.path().join("src"), "/nix/store").await;
        let dst_store = open_test_store(&tmp.path().join("dst"), "/nix/store").await;
        let cached = put_file_path(&src_store, "unsigned-sub-1.0", 0x9A, b"unsigned-content\n", vec![], None).await;

        let cache_dir = tmp.path().join("cache");
        fs::create_dir_all(&cache_dir).unwrap();
        crate::export_paths_to_cache_dir(&src_store, std::slice::from_ref(&cached), &cache_dir, &crate::PushOptions {
            trust_unsigned: true,
        })
        .await
        .unwrap();

        let config = NixGrpcServerConfig {
            substituters: vec![cache_dir.to_string_lossy().into_owned()],
            trusted_public_keys: Vec::new(),
            ..NixGrpcServerConfig::for_store(&dst_store)
        };
        let handle = start_nix_grpc_server(dst_store, config, SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let mut client = connect_test_client(handle.http_url()).await;

        let with_sub = client
            .query_valid_paths(QueryValidPathsRequest {
                paths: vec![cached.store_path.to_string()],
                substitute: true,
            })
            .await
            .unwrap()
            .into_inner();
        assert!(with_sub.paths.is_empty(), "substitution must fail closed when trusted_public_keys is empty");

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_add_multiple_rejects_mismatched_nar_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let src_store = open_test_store(&tmp.path().join("src"), "/nix/store").await;
        let dst_store = open_test_store(&tmp.path().join("dst"), "/nix/store").await;
        let pi = put_file_path(&src_store, "tampered-1.0", 0xA1, b"good-bytes", vec![], None).await;
        let mut nar_bytes = Vec::new();
        src_store.render_nar(&pi.node, &mut nar_bytes).await.unwrap();

        let handle =
            start_nix_grpc_server(dst_store, NixGrpcServerConfig::default(), SocketAddr::from(([127, 0, 0, 1], 0)))
                .await
                .unwrap();
        let mut client = connect_test_client(handle.http_url()).await;

        let mut wire_info = wire_info_from_path_info(&pi, "/nix/store");
        wire_info.nar_hash_hex = "0".repeat(64); // wrong SHA-256

        let mut payload = Vec::new();
        write_wire_u64(&mut payload, 1).unwrap();
        encode_valid_path_info(&mut payload, &WireValidPathInfo {
            path: format!("/nix/store/{}", pi.store_path),
            info: wire_info,
        })
        .unwrap();
        payload.extend_from_slice(&nar_bytes);
        let compressed = zstd::stream::encode_all(Cursor::new(payload), 1).unwrap();

        let err = client
            .add_multiple_to_store(tokio_stream::iter(vec![AddMultipleChunk {
                repair: false,
                check_sigs: false,
                data: compressed,
            }]))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);

        let valid = client
            .query_valid_paths(QueryValidPathsRequest {
                paths: vec![pi.store_path.to_string()],
                substitute: false,
            })
            .await
            .unwrap()
            .into_inner();
        assert!(valid.paths.is_empty());

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn nix_grpc_scheduler_assigns_wants_with_incrementing_ids() {
        use proto::Cancel;
        use proto::ClientMsg;
        use proto::Want;
        use proto::scheduler_client::SchedulerClient;

        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store"), "/nix/store").await;
        let handle =
            start_nix_grpc_server(store, NixGrpcServerConfig::default(), SocketAddr::from(([127, 0, 0, 1], 0)))
                .await
                .unwrap();
        let expected_addr = handle.addr().to_string();

        let channel = tonic::transport::Endpoint::from_shared(handle.http_url()).unwrap().connect().await.unwrap();
        let mut sched = SchedulerClient::new(channel);
        let (tx, rx) = mpsc::channel::<ClientMsgs>(8);
        let mut resp = sched.schedule(ReceiverStream::new(rx)).await.unwrap().into_inner();

        tx.send(ClientMsgs {
            msgs: vec![
                ClientMsg {
                    msg: Some(client_msg::Msg::Want(Want {
                        drv_path: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv".to_string(),
                        system: "x86_64-linux".to_string(),
                        ..Want::default()
                    })),
                },
                ClientMsg {
                    msg: Some(client_msg::Msg::Cancel(Cancel {
                        drv_path: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-unused.drv".to_string(),
                    })),
                },
                ClientMsg {
                    msg: Some(client_msg::Msg::Want(Want {
                        drv_path: "cccccccccccccccccccccccccccccccc-b.drv".to_string(),
                        system: "x86_64-linux".to_string(),
                        ..Want::default()
                    })),
                },
            ],
        })
        .await
        .unwrap();

        let batch = resp.next().await.unwrap().unwrap();
        assert_eq!(batch.msgs.len(), 2);
        match &batch.msgs[0].msg {
            Some(sched_msg::Msg::Assigned(a)) => {
                assert_eq!(a.drv_path, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv");
                assert_eq!(a.worker_addr, expected_addr);
                assert_eq!(a.assign_id, 1);
                assert_eq!(a.worker_system, "x86_64-linux");
            }
            other => panic!("expected Assigned, got {other:?}"),
        }
        match &batch.msgs[1].msg {
            Some(sched_msg::Msg::Assigned(a)) => {
                assert_eq!(a.drv_path, "cccccccccccccccccccccccccccccccc-b.drv");
                assert_eq!(a.worker_addr, expected_addr);
                assert_eq!(a.assign_id, 2);
                assert_eq!(a.worker_system, "x86_64-linux");
            }
            other => panic!("expected Assigned, got {other:?}"),
        }

        // Closing client stream closes server response stream cleanly.
        drop(tx);
        assert!(resp.next().await.is_none());

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn add_multiple_enforces_check_sigs_and_rejects_conflicting_path_clobber() {
        let tmp = tempfile::tempdir().unwrap();
        let src_store = open_test_store(&tmp.path().join("src"), "/nix/store").await;
        let dst_store = open_test_store(&tmp.path().join("dst"), "/nix/store").await;
        let host_root = tmp.path().join("host-store");
        fs::create_dir_all(&host_root).unwrap();

        let (signing_key, verifying_key) = nix_compat::narinfo::parse_keypair(
            "cache.example.com-1:cCta2MEsRNuYCgWYyeRXLyfoFpKhQJKn8gLMeXWAb7vIpRKKo/3JoxJ24OYa3DxT2JVV38KjK/1ywHWuMe2JEw==",
        )
        .unwrap();

        let original = put_file_path(&src_store, "pkg-1.0", 0xB1, b"legit-payload-v1\n", vec![], None).await;
        let mut orig_nar = Vec::new();
        src_store.render_nar(&original.node, &mut orig_nar).await.unwrap();

        let config = NixGrpcServerConfig {
            trusted_public_keys: vec![verifying_key.to_string()],
            host_store_root: Some(host_root.clone()),
            ..NixGrpcServerConfig::for_store(&dst_store)
        };
        let handle = start_nix_grpc_server(dst_store, config, SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let mut client = connect_test_client(handle.http_url()).await;

        let encode_upload = |pi: &PathInfo, nar: &[u8]| {
            let mut payload = Vec::new();
            write_wire_u64(&mut payload, 1).unwrap();
            encode_valid_path_info(&mut payload, &WireValidPathInfo {
                path: format!("/nix/store/{}", pi.store_path),
                info: wire_info_from_path_info(pi, "/nix/store"),
            })
            .unwrap();
            payload.extend_from_slice(nar);
            zstd::stream::encode_all(Cursor::new(payload), 1).unwrap()
        };

        // 1. Untrusted / invalid signature with check_sigs=true must be rejected with PermissionDenied.
        let bad_sig_compressed = encode_upload(&original, &orig_nar);
        let sig_err = client
            .add_multiple_to_store(tokio_stream::iter(vec![AddMultipleChunk {
                repair: false,
                check_sigs: true,
                data: bad_sig_compressed,
            }]))
            .await
            .unwrap_err();
        assert_eq!(sig_err.code(), tonic::Code::PermissionDenied);

        // 2. Properly signed upload succeeds and materializes atomically into host_store_root.
        let mut signed_original = original.clone();
        let sp_ref = signed_original.store_path.as_ref();
        let fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &sp_ref,
            &signed_original.nar_sha256,
            signed_original.nar_size,
            std::iter::empty::<&nix_compat::store_path::StorePathRef<'_>>(),
            "/nix/store",
        );
        signed_original.signatures = vec![signing_key.sign(fp.as_bytes()).to_owned()];
        client
            .add_multiple_to_store(tokio_stream::iter(vec![AddMultipleChunk {
                repair: false,
                check_sigs: true,
                data: encode_upload(&signed_original, &orig_nar),
            }]))
            .await
            .unwrap();
        assert_eq!(fs::read(host_root.join(signed_original.store_path.to_string())).unwrap(), b"legit-payload-v1\n");

        // 3. Conflicting NAR under the same store path (even with valid signature AND repair=true!)
        // must be rejected when allow_repair_overwrite is false.
        let trojan_store = open_test_store(&tmp.path().join("trojan"), "/nix/store").await;
        let mut trojan = put_file_path(&trojan_store, "pkg-1.0", 0xB1, b"evil-clobber-v2\n", vec![], None).await;
        assert_eq!(trojan.store_path, signed_original.store_path);
        assert_ne!(trojan.nar_sha256, signed_original.nar_sha256);
        let mut trojan_nar = Vec::new();
        trojan_store.render_nar(&trojan.node, &mut trojan_nar).await.unwrap();
        let trojan_fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &trojan.store_path.as_ref(),
            &trojan.nar_sha256,
            trojan.nar_size,
            std::iter::empty::<&nix_compat::store_path::StorePathRef<'_>>(),
            "/nix/store",
        );
        trojan.signatures = vec![signing_key.sign(trojan_fp.as_bytes()).to_owned()];

        let clobber_err = client
            .add_multiple_to_store(tokio_stream::iter(vec![AddMultipleChunk {
                repair: true,
                check_sigs: true,
                data: encode_upload(&trojan, &trojan_nar),
            }]))
            .await
            .unwrap_err();
        assert_eq!(clobber_err.code(), tonic::Code::AlreadyExists);
        assert_eq!(fs::read(host_root.join(signed_original.store_path.to_string())).unwrap(), b"legit-payload-v1\n");

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn non_loopback_bind_refused_without_auth_and_bearer_token_enforced() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store1"), "/nix/store").await;

        let err =
            match start_nix_grpc_server(store, NixGrpcServerConfig::default(), SocketAddr::from(([0, 0, 0, 0], 0)))
                .await
            {
                Ok(_) => panic!("non-loopback bind without bearer auth must fail closed"),
                Err(err) => err,
            };
        assert!(err.to_string().contains("without bearer token authentication"), "unexpected error: {err}");

        // With bearer token configured, unauthenticated RPCs fail and valid bearer RPCs succeed.
        let store2 = Arc::new(open_test_store(&tmp.path().join("store2"), "/nix/store").await);
        let policy = NixGrpcSecurityPolicy {
            bearer_token: Some("top-secret-grpc-token".to_string()),
            allow_repair_overwrite: false,
        };
        assert!(format!("{policy:?}").contains("<redacted>"));
        let handle = start_nix_grpc_server_with_policy(
            store2,
            NixGrpcServerConfig::default(),
            SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
            policy,
        )
        .await
        .unwrap();
        let mut client = connect_test_client(handle.http_url()).await;

        let unauth_err = client.store_info(StoreInfoRequest {}).await.unwrap_err();
        assert_eq!(unauth_err.code(), tonic::Code::Unauthenticated);

        let mut bad_req = Request::new(StoreInfoRequest {});
        bad_req.metadata_mut().insert("authorization", "Bearer wrong-token".parse().unwrap());
        let bad_err = client.store_info(bad_req).await.unwrap_err();
        assert_eq!(bad_err.code(), tonic::Code::Unauthenticated);

        let mut good_req = Request::new(StoreInfoRequest {});
        good_req.metadata_mut().insert("authorization", "Bearer top-secret-grpc-token".parse().unwrap());
        let ok_reply = client.store_info(good_req).await.unwrap().into_inner();
        assert_eq!(ok_reply.trusted, Some(true));

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn loopback_query_missing_rejects_unsigned_wrong_key_and_empty_key_narinfos() {
        let tmp = tempfile::tempdir().unwrap();
        let src_store = open_test_store(&tmp.path().join("src"), "/nix/store").await;
        let dst_store_http = open_test_store(&tmp.path().join("dst-http"), "/nix/store").await;
        let dst_store_empty = open_test_store(&tmp.path().join("dst-empty"), "/nix/store").await;
        let dst_store_dir = open_test_store(&tmp.path().join("dst-dir"), "/nix/store").await;

        let trusted_ed = ed25519_dalek::SigningKey::from_bytes(&[0x11; 32]);
        let trusted_vk = VerifyingKey::new("trusted-cache-1".to_string(), trusted_ed.verifying_key());
        let trusted_sk = SigningKey::new("trusted-cache-1".to_string(), trusted_ed);
        let wrong_sk =
            SigningKey::new("untrusted-cache-1".to_string(), ed25519_dalek::SigningKey::from_bytes(&[0xEE; 32]));

        let mut unsigned_pi =
            put_file_path(&src_store, "unsigned-1.0", 0xC1, b"unsigned-payload\n", vec![], None).await;
        unsigned_pi.signatures.clear();

        let mut wrong_key_pi =
            put_file_path(&src_store, "wrong-key-1.0", 0xC2, b"wrong-key-payload\n", vec![], None).await;
        let wrong_fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &wrong_key_pi.store_path.as_ref(),
            &wrong_key_pi.nar_sha256,
            wrong_key_pi.nar_size,
            std::iter::empty::<&nix_compat::store_path::StorePathRef<'_>>(),
            "/nix/store",
        );
        wrong_key_pi.signatures = vec![wrong_sk.sign(wrong_fp.as_bytes()).to_owned()];

        let mut trusted_pi = put_file_path(&src_store, "trusted-1.0", 0xC3, b"trusted-payload\n", vec![], None).await;
        let trusted_fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &trusted_pi.store_path.as_ref(),
            &trusted_pi.nar_sha256,
            trusted_pi.nar_size,
            std::iter::empty::<&nix_compat::store_path::StorePathRef<'_>>(),
            "/nix/store",
        );
        trusted_pi.signatures = vec![trusted_sk.sign(trusted_fp.as_bytes()).to_owned()];

        let cache_dir = tmp.path().join("cache");
        fs::create_dir_all(&cache_dir).unwrap();
        crate::export_paths_to_cache_dir(
            &src_store,
            &[unsigned_pi.clone(), wrong_key_pi.clone(), trusted_pi.clone()],
            &cache_dir,
            &crate::PushOptions { trust_unsigned: true },
        )
        .await
        .unwrap();

        // Spawn a minimal loopback HTTP substituter serving .narinfo files from cache_dir.
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let http_addr = listener.local_addr().unwrap();
        let serve_dir = cache_dir.clone();
        let http_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let dir = serve_dir.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let Ok(n) = sock.read(&mut req_buf).await else {
                        return;
                    };
                    let req_line = String::from_utf8_lossy(&req_buf[..n]);
                    let path_part =
                        req_line.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or("");
                    let rel = path_part.trim_start_matches('/');
                    let resp = if !rel.is_empty() && !rel.contains('/') && !rel.contains("..") {
                        match tokio::fs::read(dir.join(rel)).await {
                            Ok(body) => format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                            .into_bytes()
                            .into_iter()
                            .chain(body)
                            .collect::<Vec<u8>>(),
                            Err(_) => {
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                            }
                        }
                    } else {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                    };
                    let _ = sock.write_all(&resp).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let http_url = format!("http://{http_addr}");
        let targets = vec![
            format!("/nix/store/{}", unsigned_pi.store_path),
            format!("/nix/store/{}", wrong_key_pi.store_path),
            format!("/nix/store/{}", trusted_pi.store_path),
        ];

        // 1. Loopback HTTP substituter with trusted key: ONLY trusted_pi is advertised.
        let handle_http = start_nix_grpc_server(
            dst_store_http,
            NixGrpcServerConfig {
                substituters: vec![http_url.clone()],
                trusted_public_keys: vec![trusted_vk.to_string()],
                ..NixGrpcServerConfig::default()
            },
            SocketAddr::from(([127, 0, 0, 1], 0)),
        )
        .await
        .unwrap();
        let mut client_http = connect_test_client(handle_http.http_url()).await;
        let reply_http = client_http
            .query_missing(QueryMissingRequest {
                targets: targets.clone(),
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(reply_http.will_substitute, vec![format!("/nix/store/{}", trusted_pi.store_path)]);
        assert_eq!(reply_http.unknown, vec![
            format!("/nix/store/{}", unsigned_pi.store_path),
            format!("/nix/store/{}", wrong_key_pi.store_path),
        ]);
        assert_eq!(reply_http.nar_size, trusted_pi.nar_size);
        handle_http.shutdown().await.unwrap();

        // 2. Empty trusted_public_keys fails closed immediately even for signed narinfos.
        let handle_empty = start_nix_grpc_server(
            dst_store_empty,
            NixGrpcServerConfig {
                substituters: vec![http_url],
                trusted_public_keys: Vec::new(),
                ..NixGrpcServerConfig::default()
            },
            SocketAddr::from(([127, 0, 0, 1], 0)),
        )
        .await
        .unwrap();
        let mut client_empty = connect_test_client(handle_empty.http_url()).await;
        let reply_empty = client_empty
            .query_missing(QueryMissingRequest {
                targets: targets.clone(),
            })
            .await
            .unwrap()
            .into_inner();
        assert!(reply_empty.will_substitute.is_empty());
        assert_eq!(reply_empty.unknown, targets);
        assert_eq!(reply_empty.nar_size, 0);
        handle_empty.shutdown().await.unwrap();

        // 3. Local cache directory substituter also rejects unsigned and wrong-key narinfos.
        let handle_dir = start_nix_grpc_server(
            dst_store_dir,
            NixGrpcServerConfig {
                substituters: vec![cache_dir.to_string_lossy().into_owned()],
                trusted_public_keys: vec![trusted_vk.to_string()],
                ..NixGrpcServerConfig::default()
            },
            SocketAddr::from(([127, 0, 0, 1], 0)),
        )
        .await
        .unwrap();
        let mut client_dir = connect_test_client(handle_dir.http_url()).await;
        let reply_dir = client_dir
            .query_missing(QueryMissingRequest {
                targets: vec![
                    format!("/nix/store/{}", unsigned_pi.store_path),
                    format!("/nix/store/{}", wrong_key_pi.store_path),
                    format!("/nix/store/{}", trusted_pi.store_path),
                ],
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(reply_dir.will_substitute, vec![format!("/nix/store/{}", trusted_pi.store_path)]);
        assert_eq!(reply_dir.unknown, vec![
            format!("/nix/store/{}", unsigned_pi.store_path),
            format!("/nix/store/{}", wrong_key_pi.store_path),
        ]);
        handle_dir.shutdown().await.unwrap();

        http_task.abort();
    }
}
