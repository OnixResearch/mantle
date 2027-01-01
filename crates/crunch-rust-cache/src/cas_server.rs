//! Thin imperative HTTP/1.1 CAS server and read-through client backed by a
//! sharded content-addressed directory store (`<store>/objects/<aa>/<64-hex>`).
//!
//! All protocol parsing, Tailscale bind-address policy (`100.64.0.0/10` +
//! `127.0.0.1`), payload bounds, and BLAKE3 digest verification delegate to
//! `crunch_rust_cache_core::cas_http`.

use std::fs;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::net::TcpListener;
use std::net::TcpStream;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crunch_rust_cache_core::RUST_ACTION_REF_PREFIX;
use crunch_rust_cache_core::cas_http::BoundedPeerConnectTimeout;
use crunch_rust_cache_core::cas_http::CAS_HEALTH_PATH;
use crunch_rust_cache_core::cas_http::CAS_METRICS_PATH;
use crunch_rust_cache_core::cas_http::CasFailoverDecision;
use crunch_rust_cache_core::cas_http::CasHttpError;
use crunch_rust_cache_core::cas_http::CasMetricsSnapshot;
use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::CasPeerAttemptOutcome;
use crunch_rust_cache_core::cas_http::CasPeerEndpoint;
use crunch_rust_cache_core::cas_http::CasPeerLookupPlan;
use crunch_rust_cache_core::cas_http::CasRequest;
use crunch_rust_cache_core::cas_http::CasTransportMode;
use crunch_rust_cache_core::cas_http::MAX_CAS_OBJECT_BYTES;
use crunch_rust_cache_core::cas_http::MAX_HTTP_HEADER_BYTES;
use crunch_rust_cache_core::cas_http::PROMETHEUS_CONTENT_TYPE;
use crunch_rust_cache_core::cas_http::PROMETHEUS_METRICS_PATH;
use crunch_rust_cache_core::cas_http::SharedRustCasRoute;
use crunch_rust_cache_core::cas_http::decide_peer_failover;
use crunch_rust_cache_core::cas_http::parse_cas_request_line;
use crunch_rust_cache_core::cas_http::parse_peer_http_endpoint;
use crunch_rust_cache_core::cas_http::transport_mode_for_manifest;
use crunch_rust_cache_core::cas_http::validate_cas_bind_addr;
use crunch_rust_cache_core::cas_http::validate_payload_size;
use crunch_rust_cache_core::cas_http::verify_object_digest;
use crunch_rust_cache_core::fleet_peers::FleetCasPeerManifest;
use crunch_rust_cache_core::fleet_peers::rank_peers_for_host;
use crunch_rust_cache_core::shared::SHARED_RUST_ENVELOPE_REF_PREFIX;
use crunch_rust_cache_core::shared::SignedRustResultEnvelope;
use crunch_rust_cache_core::shared::validate_signed_rust_result_envelope;
use crunch_rust_cache_core::ucan::UCAN_ED25519_KEY_BYTES;
use crunch_rust_cache_core::ucan::UcanCapability;
use crunch_rust_cache_core::ucan::decode_ed25519_key_hex;
use crunch_rust_cache_core::ucan::parse_ucan_authorization_header;
use crunch_rust_cache_core::ucan::verify_ucan_token;
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;
use serde::Serialize;
use tempfile::NamedTempFile;
use thiserror::Error;

use crate::cas_iroh::IrohCasTransport;
use crate::cas_iroh::build_iroh_client_for_manifest;
use crate::cas_iroh::resolve_peer_connect_timeout_from_env;
use crate::shared::MAX_SHARED_CANDIDATES;
use crate::shared::MAX_SHARED_METADATA_BYTES;
use crate::shared::SHARED_CANDIDATE_SCHEMA;
use crate::shared::SharedRustCandidateClaim;
use crate::shared::SharedSourceLookup;

const OBJECTS_SUBDIR: &str = "objects";
const SHARED_RUST_SUBDIR: &str = "mantle-rust-shared-v1";
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_WAKE_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_ERROR_BODY_BYTES: usize = 4_096;
const HEADER_TERMINATOR: &[u8] = b"\r\n\r\n";
const CAS_HTTP_WORKER_THREADS: usize = 16;
const CAS_HTTP_PENDING_QUEUE_CAP: usize = 128;

/// Optional environment variable configuring a 64-hex Ed25519 verifying key
/// for `Authorization: Ucan <token>` enforcement on `CasHttpServer` `PUT` routes.
pub const MANTLE_CAS_UCAN_VERIFYING_KEY_ENV: &str = "MANTLE_CAS_UCAN_VERIFYING_KEY";

/// Optional environment variable pointing to a file containing a 64-hex Ed25519
/// verifying key for `Authorization: Ucan <token>` enforcement on `CasHttpServer` `PUT` routes.
pub const MANTLE_CAS_UCAN_VERIFYING_KEY_FILE_ENV: &str = "MANTLE_CAS_UCAN_VERIFYING_KEY_FILE";

/// Optional environment variable supplying a serialized Ed25519 UCAN token sent as
/// `Authorization: Ucan <token>` on CAS HTTP `PUT` requests.
pub const MANTLE_CAS_UCAN_TOKEN_ENV: &str = "MANTLE_CAS_UCAN_TOKEN";

/// Optional environment variable pointing to a file containing a serialized Ed25519
/// UCAN token sent as `Authorization: Ucan <token>` on CAS HTTP `PUT` requests.
pub const MANTLE_CAS_UCAN_TOKEN_FILE_ENV: &str = "MANTLE_CAS_UCAN_TOKEN_FILE";

/// Standard systemd `LoadCredential=` runtime directory environment variable.
pub const SYSTEMD_CREDENTIALS_DIRECTORY_ENV: &str = "CREDENTIALS_DIRECTORY";

/// Credential filename loaded from `$CREDENTIALS_DIRECTORY/cas-put.ucan` when
/// `MANTLE_CAS_UCAN_TOKEN` and `MANTLE_CAS_UCAN_TOKEN_FILE` are unset.
pub const SYSTEMD_CAS_PUT_UCAN_CREDENTIAL_NAME: &str = "cas-put.ucan";

const MAX_UCAN_ENV_FILE_BYTES: u64 = 32_768;

#[cfg(test)]
static CAS_UCAN_ENV_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[cfg(test)]
thread_local! {
    static OWNS_CAS_UCAN_ENV_WRITE_LOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn read_bounded_ucan_env_file(path: &Path, label: &str) -> Result<String, CasServerError> {
    let file = File::open(path).map_err(|source| CasServerError::Io {
        context: format!("open-{label}:{}", path.display()),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_UCAN_ENV_FILE_BYTES.saturating_add(1)).read_to_end(&mut bytes).map_err(|source| {
        CasServerError::Io {
            context: format!("read-{label}:{}", path.display()),
            source,
        }
    })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_UCAN_ENV_FILE_BYTES {
        return Err(CasServerError::Protocol(CasHttpError::PayloadTooLarge {
            size: bytes.len(),
            max: usize::try_from(MAX_UCAN_ENV_FILE_BYTES).unwrap_or(MAX_CAS_OBJECT_BYTES),
        }));
    }
    String::from_utf8(bytes)
        .map_err(|_| CasServerError::Protocol(CasHttpError::MalformedRequest(format!("invalid-{label}:non-utf8"))))
}

fn validate_ucan_header_token(raw: &str, label: &str) -> Result<String, CasServerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(format!("invalid-{label}:empty"))));
    }
    if trimmed.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | b'\0')) {
        return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(format!(
            "invalid-{label}:forbidden-control-byte"
        ))));
    }
    assert!(!trimmed.is_empty());
    assert!(!trimmed.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | b'\0')));
    Ok(trimmed.to_string())
}

/// Load an optional Ed25519 UCAN token from `MANTLE_CAS_UCAN_TOKEN`, or if unset,
/// from the file path in `MANTLE_CAS_UCAN_TOKEN_FILE`, or if both are unset,
/// from `$CREDENTIALS_DIRECTORY/cas-put.ucan` when present under systemd `LoadCredential=`.
///
/// Trims leading/trailing whitespace and fails closed if `MANTLE_CAS_UCAN_TOKEN`
/// or `MANTLE_CAS_UCAN_TOKEN_FILE` is explicitly set to an empty/whitespace-only
/// value (never silently falling through to `$CREDENTIALS_DIRECTORY`), if a
/// configured file or systemd credential is unreadable/non-regular/empty/oversized,
/// or if the token contains embedded CR, LF, or NUL bytes.
pub fn load_ucan_token_from_env() -> Result<Option<String>, CasServerError> {
    load_ucan_token_from_env_with(|key| std::env::var(key))
}

fn load_ucan_token_from_env_with<F>(mut get_env: F) -> Result<Option<String>, CasServerError>
where F: FnMut(&str) -> Result<String, std::env::VarError> {
    match get_env(MANTLE_CAS_UCAN_TOKEN_ENV) {
        Ok(raw) => return Ok(Some(validate_ucan_header_token(&raw, "ucan-token")?)),
        Err(std::env::VarError::NotPresent) => {}
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                "invalid-ucan-token:non-utf8-env".to_string(),
            )));
        }
    }

    match get_env(MANTLE_CAS_UCAN_TOKEN_FILE_ENV) {
        Ok(path_raw) => {
            let path_trimmed = path_raw.trim();
            if path_trimmed.is_empty() {
                return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                    "invalid-ucan-token-file:empty".to_string(),
                )));
            }
            if path_trimmed.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | b'\0')) {
                return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                    "invalid-ucan-token-file:forbidden-control-byte".to_string(),
                )));
            }
            let contents = read_bounded_ucan_env_file(Path::new(path_trimmed), "ucan-token-file")?;
            return Ok(Some(validate_ucan_header_token(&contents, "ucan-token-file")?));
        }
        Err(std::env::VarError::NotPresent) => {}
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                "invalid-ucan-token-file:non-utf8-env".to_string(),
            )));
        }
    }

    match get_env(SYSTEMD_CREDENTIALS_DIRECTORY_ENV) {
        Ok(dir_raw) => {
            let dir_trimmed = dir_raw.trim();
            if dir_trimmed.is_empty() {
                return Ok(None);
            }
            if dir_trimmed.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | b'\0')) {
                return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                    "invalid-ucan-credential-dir:forbidden-control-byte".to_string(),
                )));
            }
            let dir_path = Path::new(dir_trimmed);
            if !dir_path.is_absolute()
                || dir_path.components().any(|component| matches!(component, Component::ParentDir))
            {
                return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                    "invalid-ucan-credential-dir:unsafe-path".to_string(),
                )));
            }
            let cred_path = dir_path.join(SYSTEMD_CAS_PUT_UCAN_CREDENTIAL_NAME);
            match fs::symlink_metadata(&cred_path) {
                Ok(metadata) => {
                    if !metadata.file_type().is_file() {
                        return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                            "invalid-ucan-credential:not-regular-file".to_string(),
                        )));
                    }
                    let contents = read_bounded_ucan_env_file(&cred_path, "ucan-credential")?;
                    Ok(Some(validate_ucan_header_token(&contents, "ucan-credential")?))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(source) => Err(CasServerError::Io {
                    context: format!("stat-ucan-credential:{}", cred_path.display()),
                    source,
                }),
            }
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
            "invalid-ucan-credential-dir:non-utf8-env".to_string(),
        ))),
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

/// Errors returned by the CAS HTTP server, directory store, and client.
#[derive(Debug, Error)]
pub enum CasServerError {
    #[error("cas-http-protocol:{0}")]
    Protocol(#[from] CasHttpError),
    #[error("cas-http-io:{context}:{source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cas-http-remote-status:{status}:{detail}")]
    RemoteStatus { status: u16, detail: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ErrorBody {
    pub(crate) error: String,
    pub(crate) detail: String,
}

/// Lock-free atomic telemetry counters for `mantle-cas-http` server and read-through client.
#[derive(Debug, Default)]
pub struct CasMetrics {
    local_hits: AtomicU64,
    peer_hits: AtomicU64,
    misses: AtomicU64,
    blake3_rejections: AtomicU64,
    bytes_served: AtomicU64,
}

impl CasMetrics {
    /// Create a zero-initialized `CasMetrics` counter set.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            local_hits: AtomicU64::new(0),
            peer_hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            blake3_rejections: AtomicU64::new(0),
            bytes_served: AtomicU64::new(0),
        }
    }

    /// Record a verified local CAS store hit and accumulate served bytes.
    pub fn record_local_hit(&self, bytes: u64) {
        self.local_hits.fetch_add(1, Ordering::Relaxed);
        self.bytes_served.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Record a verified peer CAS hit and accumulate served bytes.
    pub fn record_peer_hit(&self, bytes: u64) {
        self.peer_hits.fetch_add(1, Ordering::Relaxed);
        self.bytes_served.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Record a CAS object lookup miss.
    pub fn record_miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a payload rejected due to BLAKE3 digest mismatch.
    pub fn record_blake3_rejection(&self) {
        self.blake3_rejections.fetch_add(1, Ordering::Relaxed);
    }

    /// Capture a pure `CasMetricsSnapshot` of all atomic counters.
    #[must_use]
    pub fn snapshot(&self) -> CasMetricsSnapshot {
        CasMetricsSnapshot {
            local_hits: self.local_hits.load(Ordering::Relaxed),
            peer_hits: self.peer_hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            blake3_rejections: self.blake3_rejections.load(Ordering::Relaxed),
            bytes_served: self.bytes_served.load(Ordering::Relaxed),
        }
    }
}

/// JSON payload returned by `GET /v1/cas/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasHealthStatus {
    pub status: String,
    pub service: String,
    pub hits: u64,
    pub peer_hits: u64,
    pub misses: u64,
    pub blake3_rejections: u64,
    pub bytes_served: u64,
    pub peer_hit_rate_permille: u64,
    pub transport_mode: CasTransportMode,
}

impl CasHealthStatus {
    #[must_use]
    pub(crate) fn from_snapshot(snapshot: CasMetricsSnapshot, transport_mode: CasTransportMode) -> Self {
        Self {
            status: "ok".to_string(),
            service: "mantle-cas-http".to_string(),
            hits: snapshot.total_hits(),
            peer_hits: snapshot.peer_hits,
            misses: snapshot.misses,
            blake3_rejections: snapshot.blake3_rejections,
            bytes_served: snapshot.bytes_served,
            peer_hit_rate_permille: snapshot.peer_hit_rate_permille(),
            transport_mode,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct StoredBody {
    pub(crate) status: &'static str,
    pub(crate) id: String,
    pub(crate) bytes: usize,
}

/// Content-addressed directory store using `<root>/objects/<aa>/<64-hex>`.
#[derive(Debug, Clone)]
pub struct CasDirectoryStore {
    root: PathBuf,
    objects_dir: PathBuf,
}

impl CasDirectoryStore {
    /// Open or initialize a content-addressed directory store at `root`.
    pub fn open(root: PathBuf) -> Result<Self, CasServerError> {
        let objects_dir = root.join(OBJECTS_SUBDIR);
        fs::create_dir_all(&objects_dir).map_err(|source| CasServerError::Io {
            context: format!("create-cas-objects-dir:{}", objects_dir.display()),
            source,
        })?;
        assert!(objects_dir.starts_with(&root));
        Ok(Self { root, objects_dir })
    }

    /// Return the store root path.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return the canonical on-disk path `<root>/objects/<aa>/<64-hex>` for `id`.
    #[must_use]
    pub fn object_path(&self, id: &CasObjectId) -> PathBuf {
        self.objects_dir.join(id.shard_prefix()).join(id.as_str())
    }

    /// Read and BLAKE3-verify an object from the store.
    ///
    /// Returns `Ok(None)` if the object does not exist. Fails closed with
    /// `CasHttpError::DigestMismatch` if on-disk bytes do not match `id`.
    pub fn get(&self, id: &CasObjectId) -> Result<Option<Vec<u8>>, CasServerError> {
        let path = self.object_path(id);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(CasServerError::Io {
                    context: format!("open-cas-object:{}", path.display()),
                    source,
                });
            }
        };

        let max_bytes = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
        let mut bytes = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|source| CasServerError::Io {
                context: format!("read-cas-object:{}", path.display()),
                source,
            })?;
        validate_payload_size(bytes.len())?;
        verify_object_digest(id, &bytes)?;
        Ok(Some(bytes))
    }

    /// Verify BLAKE3 digest and atomically store an object at `<root>/objects/<aa>/<64-hex>`.
    pub fn put(&self, id: &CasObjectId, bytes: &[u8]) -> Result<(), CasServerError> {
        validate_payload_size(bytes.len())?;
        verify_object_digest(id, bytes)?;

        let shard_dir = self.objects_dir.join(id.shard_prefix());
        fs::create_dir_all(&shard_dir).map_err(|source| CasServerError::Io {
            context: format!("create-cas-shard-dir:{}", shard_dir.display()),
            source,
        })?;

        let target_path = shard_dir.join(id.as_str());
        let mut temp = NamedTempFile::new_in(&shard_dir).map_err(|source| CasServerError::Io {
            context: format!("create-cas-temp:{}", shard_dir.display()),
            source,
        })?;
        temp.write_all(bytes).map_err(|source| CasServerError::Io {
            context: format!("write-cas-temp:{}", target_path.display()),
            source,
        })?;
        temp.as_file().sync_all().map_err(|source| CasServerError::Io {
            context: format!("sync-cas-temp:{}", target_path.display()),
            source,
        })?;
        match temp.persist_noclobber(&target_path) {
            Ok(_) => {}
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(CasServerError::Io {
                    context: format!("persist-cas-object-noclobber:{}", target_path.display()),
                    source: error.error,
                });
            }
        }

        assert!(target_path.is_file());
        Ok(())
    }

    fn shared_rust_root(&self) -> PathBuf {
        self.root.join(SHARED_RUST_SUBDIR)
    }

    fn shared_action_dir(&self, action_id: &CasObjectId) -> PathBuf {
        self.shared_rust_root().join("actions").join(action_id.as_str())
    }

    fn shared_candidate_path(&self, action_id: &CasObjectId, envelope_id: &CasObjectId) -> PathBuf {
        self.shared_action_dir(action_id).join(format!("{}.json", envelope_id.as_str()))
    }

    fn shared_envelope_path(&self, envelope_id: &CasObjectId) -> PathBuf {
        self.shared_rust_root().join("envelopes").join(format!("{}.json", envelope_id.as_str()))
    }

    fn shared_object_path(&self, object_id: &CasObjectId) -> PathBuf {
        self.shared_rust_root().join("objects").join(format!("{}.nar", object_id.as_str()))
    }

    /// List all locally stored candidate claims for `action_id`, sorted and deduplicated.
    pub fn list_shared_candidates(
        &self,
        action_id: &CasObjectId,
    ) -> Result<Vec<SharedRustCandidateClaim>, CasServerError> {
        let dir = self.shared_action_dir(action_id);
        let read_dir = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(CasServerError::Io {
                    context: format!("read-shared-action-dir:{}", dir.display()),
                    source,
                });
            }
        };
        let expected_action_ref = format!("{RUST_ACTION_REF_PREFIX}{}", action_id.as_str());
        let mut claims = Vec::new();
        for entry_res in read_dir {
            if claims.len() >= MAX_SHARED_CANDIDATES {
                break;
            }
            let Ok(entry) = entry_res else {
                continue;
            };
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(Some(bytes)) = read_bounded_optional_file(&path, MAX_SHARED_METADATA_BYTES) else {
                continue;
            };
            if let Ok(claim) = serde_json::from_slice::<SharedRustCandidateClaim>(&bytes)
                && claim.schema == SHARED_CANDIDATE_SCHEMA
                && claim.action_ref == expected_action_ref
            {
                claims.push(claim);
            }
        }
        claims.sort();
        claims.dedup();
        Ok(claims)
    }

    /// Best-effort cache of peer-discovered candidate claims into the local shared Rust store.
    pub fn cache_shared_candidates(&self, action_id: &CasObjectId, claims: &[SharedRustCandidateClaim]) {
        let expected_action_ref = format!("{RUST_ACTION_REF_PREFIX}{}", action_id.as_str());
        for claim in claims.iter().take(MAX_SHARED_CANDIDATES) {
            if claim.schema != SHARED_CANDIDATE_SCHEMA || claim.action_ref != expected_action_ref {
                continue;
            }
            let Some(env_hex) = claim.envelope_ref.strip_prefix(SHARED_RUST_ENVELOPE_REF_PREFIX) else {
                continue;
            };
            let Ok(envelope_id) = CasObjectId::parse(env_hex) else {
                continue;
            };
            if let Ok(bytes) = serde_json::to_vec(claim) {
                let route = SharedRustCasRoute::ActionCandidate {
                    action_id: action_id.clone(),
                    envelope_id,
                };
                let _ = self.put_shared_rust(&route, &bytes, false);
            }
        }
    }

    /// Read a Verus-validated keyed fleet metadata JSON record (`narinfo`, `eval-cache`,
    /// `rustc-cache`).
    pub fn get_keyed(
        &self,
        namespace: crunch_rust_cache_core::cas_http::CasKeyedNamespace,
        key: &str,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        let shard = &key[..2.min(key.len())];
        let path = self.root.join("keyed").join(namespace.dir_name()).join(shard).join(format!("{key}.json"));
        match fs::read(&path) {
            Ok(bytes) => {
                if bytes.len() > 1024 * 1024 {
                    return Err(CasServerError::Protocol(CasHttpError::PayloadTooLarge {
                        size: bytes.len(),
                        max: 1024 * 1024,
                    }));
                }
                Ok(Some(bytes))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(CasServerError::Io {
                context: format!("read-cas-keyed:{}", path.display()),
                source,
            }),
        }
    }

    /// Atomically persist a bounded Verus-validated keyed fleet metadata JSON record (<= 1 MiB).
    ///
    /// For [`CasKeyedNamespace::RustcCache`], enforces atomic write-once semantics:
    /// - Re-putting identical bytes succeeds idempotently (`Ok(())`).
    /// - Attempting to overwrite an existing key with different bytes fails closed with `409
    ///   Conflict` (`CasServerError::RemoteStatus { status: 409, .. }`).
    pub fn put_keyed(
        &self,
        namespace: crunch_rust_cache_core::cas_http::CasKeyedNamespace,
        key: &str,
        bytes: &[u8],
    ) -> Result<(), CasServerError> {
        const MAX_KEYED_BYTES: usize = 1024 * 1024;
        if bytes.len() > MAX_KEYED_BYTES {
            return Err(CasServerError::Protocol(CasHttpError::PayloadTooLarge {
                size: bytes.len(),
                max: MAX_KEYED_BYTES,
            }));
        }
        let shard = &key[..2.min(key.len())];
        let dir = self.root.join("keyed").join(namespace.dir_name()).join(shard);
        fs::create_dir_all(&dir).map_err(|source| CasServerError::Io {
            context: format!("create-cas-keyed-dir:{}", dir.display()),
            source,
        })?;
        let final_path = dir.join(format!("{key}.json"));
        let is_write_once = namespace == crunch_rust_cache_core::cas_http::CasKeyedNamespace::RustcCache;
        if is_write_once && let Some(existing) = read_bounded_optional_file(&final_path, MAX_KEYED_BYTES as u64)? {
            return if existing == bytes {
                Ok(())
            } else {
                Err(CasServerError::RemoteStatus {
                    status: 409,
                    detail: format!("rustc-cache-key-conflict:{}", namespace.canonical_path(key)),
                })
            };
        }

        let mut temp = NamedTempFile::new_in(&dir).map_err(|source| CasServerError::Io {
            context: format!("create-cas-keyed-tmp:{}", dir.display()),
            source,
        })?;
        temp.write_all(bytes).map_err(|source| CasServerError::Io {
            context: format!("write-cas-keyed-tmp:{}", final_path.display()),
            source,
        })?;
        temp.as_file().sync_all().map_err(|source| CasServerError::Io {
            context: format!("sync-cas-keyed-tmp:{}", final_path.display()),
            source,
        })?;

        if is_write_once {
            match temp.persist_noclobber(&final_path) {
                Ok(_) => Ok(()),
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let existing = read_bounded_optional_file(&final_path, MAX_KEYED_BYTES as u64)?;
                    if existing.as_deref() == Some(bytes) {
                        Ok(())
                    } else {
                        Err(CasServerError::RemoteStatus {
                            status: 409,
                            detail: format!("rustc-cache-key-conflict:{}", namespace.canonical_path(key)),
                        })
                    }
                }
                Err(error) => Err(CasServerError::Io {
                    context: format!("persist-cas-keyed-noclobber:{}", final_path.display()),
                    source: error.error,
                }),
            }
        } else {
            temp.persist(&final_path).map(|_| ()).map_err(|error| CasServerError::Io {
                context: format!("rename-cas-keyed:{}", final_path.display()),
                source: error.error,
            })
        }
    }

    /// Read a shared Rust cache entry from `<root>/mantle-rust-shared-v1/...`.
    ///
    /// For `SharedRustCasRoute::Object`, verifies BLAKE3 digest fail-closed.
    /// For `SharedRustCasRoute::ActionLookup`, synthesizes `SharedSourceLookup` JSON
    /// from locally stored candidate claims.
    pub fn get_shared_rust(&self, route: &SharedRustCasRoute) -> Result<Option<Vec<u8>>, CasServerError> {
        match route {
            SharedRustCasRoute::ActionLookup { action_id } => {
                let claims = self.list_shared_candidates(action_id)?;
                if claims.is_empty() {
                    return Ok(None);
                }
                let bytes = encode_shared_lookup_json(claims)?;
                Ok(Some(bytes))
            }
            SharedRustCasRoute::ActionCandidate { action_id, envelope_id } => {
                let path = self.shared_candidate_path(action_id, envelope_id);
                read_bounded_optional_file(&path, MAX_SHARED_METADATA_BYTES)
            }
            SharedRustCasRoute::Envelope { envelope_id } => {
                let path = self.shared_envelope_path(envelope_id);
                read_bounded_optional_file(&path, MAX_SHARED_METADATA_BYTES)
            }
            SharedRustCasRoute::Object { object_id } => {
                let path = self.shared_object_path(object_id);
                let max_bytes = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
                let Some(bytes) = read_bounded_optional_file(&path, max_bytes)? else {
                    return Ok(None);
                };
                validate_payload_size(bytes.len())?;
                verify_object_digest(object_id, &bytes)?;
                Ok(Some(bytes))
            }
        }
    }

    /// Validate and atomically persist a shared Rust cache entry under
    /// `<root>/mantle-rust-shared-v1/...`.
    ///
    /// Enforces `If-None-Match: *` immutability with `CasHttpError::PreconditionFailed`
    /// (`412 Precondition Failed`) when `if_none_match` is `true` and the target already exists.
    pub fn put_shared_rust(
        &self,
        route: &SharedRustCasRoute,
        bytes: &[u8],
        if_none_match: bool,
    ) -> Result<(), CasServerError> {
        if bytes.is_empty() {
            return Err(CasServerError::Protocol(CasHttpError::MalformedRequest("empty-shared-rust-body".to_string())));
        }
        let target_path = match route {
            SharedRustCasRoute::ActionLookup { .. } => {
                return Err(CasServerError::Protocol(CasHttpError::MethodNotAllowed("PUT".to_string())));
            }
            SharedRustCasRoute::ActionCandidate { action_id, envelope_id } => {
                validate_shared_metadata_size(bytes.len())?;
                let claim = serde_json::from_slice::<SharedRustCandidateClaim>(bytes).map_err(|_| {
                    CasServerError::Protocol(CasHttpError::MalformedRequest("invalid-candidate-claim-json".to_string()))
                })?;
                let expected_action = format!("{RUST_ACTION_REF_PREFIX}{}", action_id.as_str());
                let expected_envelope = format!("{SHARED_RUST_ENVELOPE_REF_PREFIX}{}", envelope_id.as_str());
                if claim.schema != SHARED_CANDIDATE_SCHEMA
                    || claim.action_ref != expected_action
                    || claim.envelope_ref != expected_envelope
                {
                    return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                        "candidate-claim-route-mismatch".to_string(),
                    )));
                }
                self.shared_candidate_path(action_id, envelope_id)
            }
            SharedRustCasRoute::Envelope { envelope_id } => {
                validate_shared_metadata_size(bytes.len())?;
                let signed = serde_json::from_slice::<SignedRustResultEnvelope>(bytes).map_err(|_| {
                    CasServerError::Protocol(CasHttpError::MalformedRequest("invalid-envelope-schema".to_string()))
                })?;
                validate_signed_rust_result_envelope(&signed).map_err(|err| {
                    CasServerError::Protocol(CasHttpError::MalformedRequest(format!(
                        "invalid-envelope-digest:{}",
                        err.code()
                    )))
                })?;
                let expected_envelope_ref = format!("{SHARED_RUST_ENVELOPE_REF_PREFIX}{}", envelope_id.as_str());
                if signed.envelope.envelope_ref != expected_envelope_ref {
                    return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                        "envelope-id-digest-mismatch".to_string(),
                    )));
                }
                self.shared_envelope_path(envelope_id)
            }
            SharedRustCasRoute::Object { object_id } => {
                validate_payload_size(bytes.len())?;
                verify_object_digest(object_id, bytes)?;
                self.shared_object_path(object_id)
            }
        };

        let parent = target_path.parent().ok_or_else(|| {
            CasServerError::Protocol(CasHttpError::MalformedRequest("missing-shared-target-parent".to_string()))
        })?;
        fs::create_dir_all(parent).map_err(|source| CasServerError::Io {
            context: format!("create-shared-rust-dir:{}", parent.display()),
            source,
        })?;

        let _ = if_none_match;
        if target_path.exists() {
            return Err(CasServerError::Protocol(CasHttpError::PreconditionFailed(route.canonical_path())));
        }

        let mut temp = NamedTempFile::new_in(parent).map_err(|source| CasServerError::Io {
            context: format!("create-shared-rust-temp:{}", parent.display()),
            source,
        })?;
        temp.write_all(bytes).map_err(|source| CasServerError::Io {
            context: format!("write-shared-rust-temp:{}", target_path.display()),
            source,
        })?;
        temp.as_file().sync_all().map_err(|source| CasServerError::Io {
            context: format!("sync-shared-rust-temp:{}", target_path.display()),
            source,
        })?;
        // Unconditional persist_noclobber: immutable CAS/envelope/candidate routes can never be
        // overwritten even when the client omits `If-None-Match: *`.
        temp.persist_noclobber(&target_path).map_err(|error| {
            if error.error.kind() == std::io::ErrorKind::AlreadyExists {
                CasServerError::Protocol(CasHttpError::PreconditionFailed(route.canonical_path()))
            } else {
                CasServerError::Io {
                    context: format!("persist-shared-rust-noclobber:{}", target_path.display()),
                    source: error.error,
                }
            }
        })?;
        assert!(target_path.is_file());
        Ok(())
    }
}

fn validate_shared_metadata_size(size: usize) -> Result<(), CasServerError> {
    let max_meta = usize::try_from(MAX_SHARED_METADATA_BYTES).unwrap_or(MAX_CAS_OBJECT_BYTES).min(MAX_CAS_OBJECT_BYTES);
    if size > max_meta {
        return Err(CasServerError::Protocol(CasHttpError::PayloadTooLarge { size, max: max_meta }));
    }
    Ok(())
}

fn read_bounded_optional_file(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, CasServerError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(CasServerError::Io {
                context: format!("open-shared-rust-file:{}", path.display()),
                source,
            });
        }
    };
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| CasServerError::Io {
            context: format!("read-shared-rust-file:{}", path.display()),
            source,
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(CasServerError::Protocol(CasHttpError::PayloadTooLarge {
            size: bytes.len(),
            max: usize::try_from(max_bytes).unwrap_or(MAX_CAS_OBJECT_BYTES),
        }));
    }
    Ok(Some(bytes))
}

fn encode_shared_lookup_json(mut candidates: Vec<SharedRustCandidateClaim>) -> Result<Vec<u8>, CasServerError> {
    candidates.sort();
    candidates.dedup();
    candidates.truncate(MAX_SHARED_CANDIDATES);
    let lookup = SharedSourceLookup {
        candidates,
        metadata_bytes: 0,
    };
    serde_json::to_vec(&lookup).map_err(|err| {
        CasServerError::Protocol(CasHttpError::MalformedRequest(format!("encode-shared-lookup-json:{err}")))
    })
}

/// Bounded 1-hop read-through peer fetch configuration for `CasHttpServer`.
#[derive(Clone, Debug)]
pub struct CasReadThroughConfig {
    pub manifest: crunch_rust_cache_core::fleet_peers::FleetCasPeerManifest,
    pub local_host: String,
    pub client: Arc<CasHttpClient>,
}

/// Tailscale-only HTTP/1.1 CAS server.
pub struct CasHttpServer {
    listener: TcpListener,
    local_addr: SocketAddrV4,
    store: CasDirectoryStore,
    metrics: Arc<CasMetrics>,
    transport_mode: CasTransportMode,
    read_through: Option<Arc<CasReadThroughConfig>>,
    put_bearer_token: Option<Arc<String>>,
    ucan_verifying_key: Option<[u8; UCAN_ED25519_KEY_BYTES]>,
}

impl CasHttpServer {
    /// Validate `addr` against Tailscale CGNAT/loopback policy and bind the TCP listener.
    ///
    /// Fails closed with `CasHttpError::NonTailscaleBind` BEFORE creating a socket
    /// if `addr` is `0.0.0.0`, a public IP, a LAN IP, or IPv6.
    pub fn bind(addr: SocketAddr, store_root: PathBuf) -> Result<Self, CasServerError> {
        Self::bind_with_mode(addr, store_root, CasTransportMode::DualStack)
    }

    /// Validate `addr` against Tailscale CGNAT/loopback policy, bind the TCP
    /// listener, and advertise `transport_mode` in health telemetry.
    ///
    /// Fails closed with `CasHttpError::TransportPolicyRejected` BEFORE binding
    /// any TCP socket when `transport_mode` is `CasTransportMode::IrohOnly`.
    pub fn bind_with_mode(
        addr: SocketAddr,
        store_root: PathBuf,
        transport_mode: CasTransportMode,
    ) -> Result<Self, CasServerError> {
        if transport_mode == CasTransportMode::IrohOnly {
            return Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(format!(
                "mode={transport_mode}:http-tcp-bind-rejected:{addr}"
            ))));
        }
        let validated_addr = validate_cas_bind_addr(addr)?;
        let store = CasDirectoryStore::open(store_root)?;
        let listener = TcpListener::bind(validated_addr).map_err(|source| CasServerError::Io {
            context: format!("bind-cas-listener:{validated_addr}"),
            source,
        })?;
        let bound_addr = listener.local_addr().map_err(|source| CasServerError::Io {
            context: "cas-listener-local-addr".to_string(),
            source,
        })?;
        let local_addr = validate_cas_bind_addr(bound_addr)?;
        Ok(Self {
            listener,
            local_addr,
            store,
            metrics: Arc::new(CasMetrics::new()),
            transport_mode,
            read_through: None,
            put_bearer_token: None,
            ucan_verifying_key: None,
        })
    }

    /// Require a shared bearer token on `PUT` requests (verified in constant time).
    /// Non-loopback `PUT` requests are refused fail-closed when no bearer token is configured.
    #[must_use]
    pub fn with_put_bearer_token(mut self, token: impl Into<String>) -> Self {
        let tok = token.into();
        if !tok.trim().is_empty() {
            self.put_bearer_token = Some(Arc::new(tok));
        }
        self
    }

    /// Configure a trusted Ed25519 verifying key (64 lowercase hex characters)
    /// for `Authorization: Ucan <token>` capability verification on `PUT` requests.
    ///
    /// Fails closed if `verifying_key_hex` is not a valid 32-byte Ed25519 public key.
    pub fn with_ucan_verifying_key(mut self, verifying_key_hex: impl Into<String>) -> Result<Self, CasServerError> {
        let raw = verifying_key_hex.into();
        let key_bytes = decode_ed25519_key_hex(&raw).map_err(|err| {
            CasServerError::Protocol(CasHttpError::MalformedRequest(format!("invalid-ucan-verifying-key:{err}")))
        })?;
        VerifyingKey::from_bytes(&key_bytes).map_err(|_| {
            CasServerError::Protocol(CasHttpError::MalformedRequest(
                "invalid-ucan-verifying-key:invalid-ed25519-point".to_string(),
            ))
        })?;
        self.ucan_verifying_key = Some(key_bytes);
        Ok(self)
    }

    /// Optionally configure the UCAN verifying key from `MANTLE_CAS_UCAN_VERIFYING_KEY`,
    /// or if unset from the file path in `MANTLE_CAS_UCAN_VERIFYING_KEY_FILE`.
    ///
    /// Fails closed if either variable is non-UTF-8, if the referenced file is
    /// unreadable/oversized, or if the contents are not a valid 64-hex Ed25519 public key.
    pub fn with_ucan_verifying_key_from_env(self) -> Result<Self, CasServerError> {
        match std::env::var(MANTLE_CAS_UCAN_VERIFYING_KEY_ENV) {
            Ok(raw) if !raw.trim().is_empty() => return self.with_ucan_verifying_key(raw),
            Ok(_) | Err(std::env::VarError::NotPresent) => {}
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                    "invalid-ucan-verifying-key:non-utf8-env".to_string(),
                )));
            }
        }

        match std::env::var(MANTLE_CAS_UCAN_VERIFYING_KEY_FILE_ENV) {
            Ok(path_raw) => {
                let path_trimmed = path_raw.trim();
                if path_trimmed.is_empty() {
                    return Ok(self);
                }
                if path_trimmed.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | b'\0')) {
                    return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                        "invalid-ucan-verifying-key-file:forbidden-control-byte".to_string(),
                    )));
                }
                let contents = read_bounded_ucan_env_file(Path::new(path_trimmed), "ucan-verifying-key-file")?;
                self.with_ucan_verifying_key(contents)
            }
            Err(std::env::VarError::NotPresent) => Ok(self),
            Err(std::env::VarError::NotUnicode(_)) => Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                "invalid-ucan-verifying-key-file:non-utf8-env".to_string(),
            ))),
        }
    }

    /// Enable bounded 1-hop BLAKE3-verified read-through peer fetching on local
    /// `GET /v1/cas/objects/<id>` misses, sharing this server's `CasMetrics`.
    ///
    /// Automatically wires a `CasIrohClient` for remote `iroh://<64-hex>` peers
    /// declared in `manifest`. When `manifest.transport == "iroh-only"`, the
    /// read-through peer client is locked to `CasTransportMode::IrohOnly` (never
    /// falling back to Tailscale HTTP) and the local HTTP listener must be
    /// loopback-only (`127.0.0.1`).
    pub fn with_read_through(
        self,
        manifest: crunch_rust_cache_core::fleet_peers::FleetCasPeerManifest,
        local_host: String,
    ) -> Result<Self, CasServerError> {
        let peer_mode = transport_mode_for_manifest(&manifest);
        if peer_mode == CasTransportMode::IrohOnly && !self.local_addr.ip().is_loopback() {
            return Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(format!(
                "mode={peer_mode}:http-non-loopback-bind-rejected:{}",
                self.local_addr
            ))));
        }
        let _peer_timeout = resolve_peer_connect_timeout_from_env()?;
        let iroh_transport =
            build_iroh_client_for_manifest(&manifest, &local_host)?.map(|client| client as Arc<dyn IrohCasTransport>);
        Ok(self.with_read_through_transport(manifest, local_host, iroh_transport))
    }

    /// Enable bounded 1-hop BLAKE3-verified read-through peer fetching with an
    /// explicit optional `IrohCasTransport` backend, sharing this server's `CasMetrics`.
    ///
    /// Uses [`BoundedPeerConnectTimeout`] (`1500ms` canonical default, or
    /// `MANTLE_CAS_PEER_TIMEOUT_MS` strictly within `[100ms, 2500ms]`) so offline
    /// peers never stall local read-through.
    #[must_use]
    pub fn with_read_through_transport(
        mut self,
        manifest: crunch_rust_cache_core::fleet_peers::FleetCasPeerManifest,
        local_host: String,
        iroh_transport: Option<Arc<dyn IrohCasTransport>>,
    ) -> Self {
        let peer_mode = match transport_mode_for_manifest(&manifest) {
            CasTransportMode::IrohOnly => CasTransportMode::IrohOnly,
            CasTransportMode::DualStack => self.transport_mode,
        };
        let peer_timeout =
            resolve_peer_connect_timeout_from_env().unwrap_or_else(|_| BoundedPeerConnectTimeout::canonical_default());
        let mut client = CasHttpClient::with_bounded_peer_timeout(peer_timeout)
            .with_metrics(Arc::clone(&self.metrics))
            .with_transport_mode(peer_mode)
            .with_no_forward(true);
        if let Some(transport) = iroh_transport {
            client = client.with_iroh_transport(transport);
        }
        self.read_through = Some(Arc::new(CasReadThroughConfig {
            manifest,
            local_host,
            client: Arc::new(client),
        }));
        self
    }

    /// Return the bound IPv4 socket address (useful when bound to `127.0.0.1:0`).
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddrV4 {
        self.local_addr
    }

    /// Return a reference to the backing content-addressed directory store.
    #[must_use]
    pub const fn store(&self) -> &CasDirectoryStore {
        &self.store
    }

    /// Return the shared atomic metrics counters for this server.
    #[must_use]
    pub const fn metrics(&self) -> &Arc<CasMetrics> {
        &self.metrics
    }

    /// Return the configured transport admission mode.
    #[must_use]
    pub const fn transport_mode(&self) -> CasTransportMode {
        self.transport_mode
    }

    /// Accept and handle a single HTTP/1.1 connection.
    pub fn serve_one(&self) -> Result<(), CasServerError> {
        let (stream, _) = self.listener.accept().map_err(|source| CasServerError::Io {
            context: "accept-cas-connection".to_string(),
            source,
        })?;
        handle_connection(
            stream,
            self.local_addr,
            &self.store,
            &self.metrics,
            self.transport_mode,
            self.read_through.as_deref(),
            PutAuthConfig {
                put_bearer_token: self.put_bearer_token.as_deref().map(String::as_str),
                ucan_verifying_key: self.ucan_verifying_key.as_ref(),
            },
        )
    }

    /// Spawn the server accept loop and a bounded worker thread pool so a stalled client cannot
    /// block the accept thread or other connections.
    pub fn spawn(self) -> Result<CasServerHandle, CasServerError> {
        let local_addr = self.local_addr;
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_accept = Arc::clone(&shutdown);
        let listener = self.listener;
        let store = Arc::new(self.store);
        let metrics = Arc::clone(&self.metrics);
        let transport_mode = self.transport_mode;
        let read_through = self.read_through;
        let put_bearer_token = self.put_bearer_token;
        let ucan_verifying_key = self.ucan_verifying_key;

        let (tx, rx) = mpsc::sync_channel::<TcpStream>(CAS_HTTP_PENDING_QUEUE_CAP);
        let rx = Arc::new(Mutex::new(rx));
        let mut workers = Vec::with_capacity(CAS_HTTP_WORKER_THREADS);
        for worker_idx in 0..CAS_HTTP_WORKER_THREADS {
            let rx_worker = Arc::clone(&rx);
            let store_worker = Arc::clone(&store);
            let metrics_worker = Arc::clone(&metrics);
            let read_through_worker = read_through.clone();
            let put_token_worker = put_bearer_token.clone();
            let worker_handle = thread::Builder::new()
                .name(format!("mantle-cas-http-w{worker_idx}"))
                .spawn(move || {
                    loop {
                        let stream = {
                            let Ok(guard) = rx_worker.lock() else {
                                break;
                            };
                            match guard.recv() {
                                Ok(stream) => stream,
                                Err(_) => break,
                            }
                        };
                        let _ = handle_connection(
                            stream,
                            local_addr,
                            &store_worker,
                            &metrics_worker,
                            transport_mode,
                            read_through_worker.as_deref(),
                            PutAuthConfig {
                                put_bearer_token: put_token_worker.as_deref().map(String::as_str),
                                ucan_verifying_key: ucan_verifying_key.as_ref(),
                            },
                        );
                    }
                })
                .map_err(|source| CasServerError::Io {
                    context: format!("spawn-cas-http-worker-{worker_idx}"),
                    source,
                })?;
            workers.push(worker_handle);
        }

        let join = thread::Builder::new()
            .name("mantle-cas-http".to_string())
            .spawn(move || {
                while !shutdown_accept.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if shutdown_accept.load(Ordering::Acquire) {
                                break;
                            }
                            if tx.try_send(stream).is_err() {
                                // Queue saturated: drop excess connection cleanly rather than
                                // blocking accept.
                            }
                        }
                        Err(_) => {
                            if shutdown_accept.load(Ordering::Acquire) {
                                break;
                            }
                        }
                    }
                }
                drop(tx);
            })
            .map_err(|source| CasServerError::Io {
                context: "spawn-cas-http-thread".to_string(),
                source,
            })?;

        Ok(CasServerHandle {
            local_addr,
            shutdown,
            metrics,
            transport_mode,
            join: Some(join),
            workers,
        })
    }
}

/// Handle to a running background `CasHttpServer`. Shuts down cleanly on drop.
pub struct CasServerHandle {
    local_addr: SocketAddrV4,
    shutdown: Arc<AtomicBool>,
    metrics: Arc<CasMetrics>,
    transport_mode: CasTransportMode,
    join: Option<JoinHandle<()>>,
    workers: Vec<JoinHandle<()>>,
}

impl CasServerHandle {
    /// Return the bound IPv4 socket address of the running server.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddrV4 {
        self.local_addr
    }

    /// Return the shared atomic metrics counters for this server.
    #[must_use]
    pub const fn metrics(&self) -> &Arc<CasMetrics> {
        &self.metrics
    }

    /// Return the configured transport admission mode of the running server.
    #[must_use]
    pub const fn transport_mode(&self) -> CasTransportMode {
        self.transport_mode
    }

    /// Signal shutdown, wake the accept loop, and join the accept and worker threads.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&SocketAddr::V4(self.local_addr), SHUTDOWN_WAKE_TIMEOUT);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl Drop for CasServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Thin HTTP/1.1 + Iroh QUIC CAS client enforcing Tailscale-only peer addresses,
/// `MAX_CAS_OBJECT_BYTES`, and fail-closed BLAKE3 digest verification.
#[derive(Debug, Clone)]
pub struct CasHttpClient {
    timeout: Duration,
    metrics: Arc<CasMetrics>,
    transport_mode: CasTransportMode,
    iroh_transport: Option<Arc<dyn IrohCasTransport>>,
    no_forward: bool,
    ucan_token: Option<String>,
}

impl Default for CasHttpClient {
    fn default() -> Self {
        Self::new(DEFAULT_IO_TIMEOUT)
    }
}

impl CasHttpClient {
    /// Create a new CAS HTTP client with the given connect and I/O timeout.
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            metrics: Arc::new(CasMetrics::new()),
            transport_mode: CasTransportMode::DualStack,
            iroh_transport: None,
            no_forward: false,
            ucan_token: None,
        }
    }

    /// Create a new CAS HTTP client pinned to a compile-time sealed [`BoundedPeerConnectTimeout`].
    #[must_use]
    pub fn with_bounded_peer_timeout(timeout: BoundedPeerConnectTimeout) -> Self {
        Self::new(timeout.as_duration())
    }

    /// Override the cumulative connect and I/O deadline applied to each HTTP request.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Attach an Ed25519 UCAN token sent as `Authorization: Ucan <token>` on `PUT` requests.
    #[must_use]
    pub fn with_ucan_token(mut self, token: impl Into<String>) -> Self {
        let tok = token.into();
        let trimmed = tok.trim();
        if !trimmed.is_empty() {
            self.ucan_token = Some(trimmed.to_string());
        }
        self
    }

    /// Emit `X-Mantle-Cas-No-Forward: 1` on requests so peer servers do not
    /// perform recursive multi-hop read-through forwarding.
    #[must_use]
    pub const fn with_no_forward(mut self, no_forward: bool) -> Self {
        self.no_forward = no_forward;
        self
    }

    /// Attach a shared `CasMetrics` counter set to this client (e.g., to share
    /// read-through counters with a local `CasHttpServer`).
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<CasMetrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Configure the transport admission policy for peer lookups.
    #[must_use]
    pub const fn with_transport_mode(mut self, mode: CasTransportMode) -> Self {
        self.transport_mode = mode;
        self
    }

    /// Attach a real Iroh/QUIC transport backend for `CasPeerEndpoint::Iroh` lookups.
    #[must_use]
    pub fn with_iroh_transport(mut self, transport: Arc<dyn IrohCasTransport>) -> Self {
        self.iroh_transport = Some(transport);
        self
    }

    /// Return the client's atomic metrics counters.
    #[must_use]
    pub const fn metrics(&self) -> &Arc<CasMetrics> {
        &self.metrics
    }

    /// Return the client's configured transport admission mode.
    #[must_use]
    pub const fn transport_mode(&self) -> CasTransportMode {
        self.transport_mode
    }

    fn ensure_http_transport_allowed(&self, addr: SocketAddr) -> Result<(), CasServerError> {
        if self.transport_mode == CasTransportMode::IrohOnly {
            return Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(format!(
                "mode={}:http-socket-rejected:{addr}",
                self.transport_mode
            ))));
        }
        Ok(())
    }

    /// Check `GET /v1/cas/health` on a Tailscale/loopback CAS peer.
    pub fn health(&self, addr: SocketAddr) -> Result<(), CasServerError> {
        let _ = self.health_status(addr)?;
        Ok(())
    }

    /// Fetch and decode `GET /v1/cas/health` JSON telemetry from a CAS peer.
    pub fn health_status(&self, addr: SocketAddr) -> Result<CasHealthStatus, CasServerError> {
        self.ensure_http_transport_allowed(addr)?;
        let validated = validate_cas_bind_addr(addr)?;
        let (status, body) = self.send_request(validated, "GET", CAS_HEALTH_PATH, &[])?;
        if status == 200 {
            return serde_json::from_slice::<CasHealthStatus>(&body).map_err(|err| {
                CasServerError::Protocol(CasHttpError::MalformedRequest(format!("invalid-health-json:{err}")))
            });
        }
        Err(map_error_status(status, &body))
    }

    /// Fetch Prometheus text exposition from `GET /v1/cas/metrics`.
    pub fn metrics_text(&self, addr: SocketAddr) -> Result<String, CasServerError> {
        self.fetch_metrics_path(addr, CAS_METRICS_PATH)
    }

    /// Fetch Prometheus text exposition from `GET /metrics`.
    pub fn prometheus_metrics_text(&self, addr: SocketAddr) -> Result<String, CasServerError> {
        self.fetch_metrics_path(addr, PROMETHEUS_METRICS_PATH)
    }

    fn fetch_metrics_path(&self, addr: SocketAddr, path: &str) -> Result<String, CasServerError> {
        self.ensure_http_transport_allowed(addr)?;
        let validated = validate_cas_bind_addr(addr)?;
        let (status, body) = self.send_request(validated, "GET", path, &[])?;
        if status == 200 {
            return String::from_utf8(body).map_err(|_| {
                CasServerError::Protocol(CasHttpError::MalformedRequest("non-utf8-metrics-body".to_string()))
            });
        }
        Err(map_error_status(status, &body))
    }

    /// Store an object via `PUT /v1/cas/objects/<id>`.
    ///
    /// Validates the peer address and payload size locally, then sends the
    /// payload to the server (which enforces BLAKE3 verification and returns
    /// `400 DigestMismatch` on any mismatch).
    pub fn put_object(&self, addr: SocketAddr, id: &CasObjectId, bytes: &[u8]) -> Result<(), CasServerError> {
        self.ensure_http_transport_allowed(addr)?;
        let validated = validate_cas_bind_addr(addr)?;
        validate_payload_size(bytes.len())?;
        let path = id.object_path();
        let (status, body) = self.send_request(validated, "PUT", &path, bytes)?;
        if status == 200 || status == 201 {
            return Ok(());
        }
        Err(map_error_status(status, &body))
    }

    /// Fetch an object via `GET /v1/cas/objects/<id>` and verify its BLAKE3 digest.
    ///
    /// Returns `Ok(None)` on `404 Not Found`. Fails closed with
    /// `CasHttpError::DigestMismatch` if the peer returns bytes that do not match `id`.
    pub fn get_object(&self, addr: SocketAddr, id: &CasObjectId) -> Result<Option<Vec<u8>>, CasServerError> {
        self.get_object_with_prefix(addr, "", id)
    }

    /// Execute an ordered read-through lookup across `plan.targets`.
    ///
    /// Checks `local_store` first when provided. On a remote hit, verifies the
    /// BLAKE3 digest and populates `local_store` (if provided) before returning.
    /// Records local hits, peer hits, misses, BLAKE3 rejections, and bytes served
    /// in `self.metrics`, and fails over to subsequent peers on BLAKE3 corruption.
    pub fn fetch_through_plan(
        &self,
        plan: &CasPeerLookupPlan,
        local_store: Option<&CasDirectoryStore>,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        if let Some(store) = local_store {
            match store.get(&plan.object_id) {
                Ok(Some(local_bytes)) => {
                    self.metrics.record_local_hit(local_bytes.len() as u64);
                    return Ok(Some(local_bytes));
                }
                Ok(None) => {}
                Err(CasServerError::Protocol(error @ CasHttpError::DigestMismatch { .. })) => {
                    self.metrics.record_blake3_rejection();
                    return Err(CasServerError::Protocol(error));
                }
                Err(error) => return Err(error),
            }
        }

        let mut last_digest_error: Option<CasServerError> = None;

        for (index, target) in plan.targets.iter().enumerate() {
            let has_remaining = index + 1 < plan.targets.len();
            let endpoint = match CasPeerEndpoint::parse(&target.cache_endpoint) {
                Ok(endpoint) => endpoint,
                Err(err) => {
                    let decision = decide_peer_failover(
                        &CasPeerAttemptOutcome::TransportPolicyRejected(err.to_string()),
                        has_remaining,
                    );
                    if matches!(decision, CasFailoverDecision::FailoverToNextPeer { .. }) {
                        continue;
                    }
                    break;
                }
            };

            if let Err(policy_err) = endpoint.validate_for_mode(self.transport_mode) {
                let decision = decide_peer_failover(
                    &CasPeerAttemptOutcome::TransportPolicyRejected(policy_err.to_string()),
                    has_remaining,
                );
                if matches!(decision, CasFailoverDecision::FailoverToNextPeer { .. }) {
                    continue;
                }
                break;
            }

            let fetch_result = match endpoint {
                CasPeerEndpoint::HttpTailnet { url } => {
                    let Ok((peer_addr, prefix)) = parse_peer_http_endpoint(&url) else {
                        continue;
                    };
                    self.get_object_with_prefix(SocketAddr::V4(peer_addr), &prefix, &plan.object_id)
                }
                CasPeerEndpoint::Iroh { endpoint_id, alpn } => {
                    let Some(transport) = &self.iroh_transport else {
                        let decision = decide_peer_failover(
                            &CasPeerAttemptOutcome::TransportError("iroh-transport-not-configured".to_string()),
                            has_remaining,
                        );
                        if matches!(decision, CasFailoverDecision::FailoverToNextPeer { .. }) {
                            continue;
                        }
                        break;
                    };
                    transport.get_object(&endpoint_id, alpn, &plan.object_id)
                }
            };

            match fetch_result {
                Ok(Some(bytes)) => {
                    let _ = decide_peer_failover(&CasPeerAttemptOutcome::Hit { bytes_len: bytes.len() }, has_remaining);
                    if let Some(store) = local_store {
                        store.put(&plan.object_id, &bytes)?;
                    }
                    self.metrics.record_peer_hit(bytes.len() as u64);
                    return Ok(Some(bytes));
                }
                Ok(None) => {
                    let decision = decide_peer_failover(&CasPeerAttemptOutcome::NotFound, has_remaining);
                    if matches!(decision, CasFailoverDecision::FailoverToNextPeer { .. }) {
                        continue;
                    }
                    break;
                }
                Err(CasServerError::Protocol(CasHttpError::DigestMismatch { expected, actual })) => {
                    let outcome = CasPeerAttemptOutcome::DigestMismatch {
                        expected: expected.clone(),
                        actual: actual.clone(),
                    };
                    let decision = decide_peer_failover(&outcome, has_remaining);
                    match decision {
                        CasFailoverDecision::FailoverToNextPeer {
                            record_blake3_rejection,
                        } => {
                            if record_blake3_rejection {
                                self.metrics.record_blake3_rejection();
                            }
                            last_digest_error =
                                Some(CasServerError::Protocol(CasHttpError::DigestMismatch { expected, actual }));
                            continue;
                        }
                        CasFailoverDecision::ExhaustedMiss {
                            record_blake3_rejection,
                        } => {
                            if record_blake3_rejection {
                                self.metrics.record_blake3_rejection();
                            }
                            last_digest_error =
                                Some(CasServerError::Protocol(CasHttpError::DigestMismatch { expected, actual }));
                            break;
                        }
                        CasFailoverDecision::AcceptHit => unreachable!(),
                    }
                }
                Err(CasServerError::Io { context, .. }) => {
                    let decision = decide_peer_failover(&CasPeerAttemptOutcome::TransportError(context), has_remaining);
                    if matches!(decision, CasFailoverDecision::FailoverToNextPeer { .. }) {
                        continue;
                    }
                    break;
                }
                Err(error) => return Err(error),
            }
        }

        self.metrics.record_miss();
        if let Some(err) = last_digest_error {
            return Err(err);
        }
        Ok(None)
    }

    fn get_object_with_prefix(
        &self,
        addr: SocketAddr,
        prefix: &str,
        id: &CasObjectId,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        self.ensure_http_transport_allowed(addr)?;
        let validated = validate_cas_bind_addr(addr)?;
        let path = format!("{prefix}{}", id.object_path());
        let (status, body) = self.send_request(validated, "GET", &path, &[])?;
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            return Err(map_error_status(status, &body));
        }
        validate_payload_size(body.len())?;
        verify_object_digest(id, &body)?;
        Ok(Some(body))
    }

    fn get_shared_rust_http(
        &self,
        addr: SocketAddr,
        prefix: &str,
        route: &SharedRustCasRoute,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        self.ensure_http_transport_allowed(addr)?;
        let validated = validate_cas_bind_addr(addr)?;
        let path = format!("{prefix}{}", route.canonical_path());
        let (status, body) = self.send_request(validated, "GET", &path, &[])?;
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            return Err(map_error_status(status, &body));
        }
        validate_payload_size(body.len())?;
        if let SharedRustCasRoute::Object { object_id } = route {
            verify_object_digest(object_id, &body)?;
        }
        Ok(Some(body))
    }

    /// Aggregate candidate claims for `action_id` across all ranked remote peers
    /// over Iroh QUIC (`/onix/mantle-cas/1`) or Tailscale HTTP.
    pub fn fetch_shared_rust_candidates_from_peers(
        &self,
        manifest: &FleetCasPeerManifest,
        local_host: &str,
        action_id: &CasObjectId,
    ) -> Vec<SharedRustCandidateClaim> {
        let route = SharedRustCasRoute::ActionLookup {
            action_id: action_id.clone(),
        };
        let expected_action_ref = format!("{RUST_ACTION_REF_PREFIX}{}", action_id.as_str());
        let ranked = rank_peers_for_host(manifest, local_host, None);
        let mut merged = Vec::new();
        for peer in ranked {
            if merged.len() >= MAX_SHARED_CANDIDATES {
                break;
            }
            let Ok(endpoint) = CasPeerEndpoint::parse(&peer.cache_endpoint) else {
                continue;
            };
            if endpoint.validate_for_mode(self.transport_mode).is_err() {
                continue;
            }
            let fetch_result = match endpoint {
                CasPeerEndpoint::HttpTailnet { url } => {
                    let Ok((peer_addr, prefix)) = parse_peer_http_endpoint(&url) else {
                        continue;
                    };
                    self.get_shared_rust_http(SocketAddr::V4(peer_addr), &prefix, &route)
                }
                CasPeerEndpoint::Iroh { endpoint_id, alpn } => {
                    let Some(transport) = &self.iroh_transport else {
                        continue;
                    };
                    transport.get_shared_rust(&endpoint_id, alpn, &route)
                }
            };
            let Ok(Some(bytes)) = fetch_result else {
                continue;
            };
            let Ok(lookup) = serde_json::from_slice::<SharedSourceLookup>(&bytes) else {
                continue;
            };
            for claim in lookup.candidates {
                if merged.len() >= MAX_SHARED_CANDIDATES {
                    break;
                }
                if claim.schema == SHARED_CANDIDATE_SCHEMA && claim.action_ref == expected_action_ref {
                    merged.push(claim);
                }
            }
        }
        merged.sort();
        merged.dedup();
        merged
    }

    /// Bounded 1-hop read-through fetch for a shared Rust candidate, envelope, or
    /// BLAKE3-verified NAR object across ranked remote peers.
    pub fn fetch_shared_rust_from_peers(
        &self,
        manifest: &FleetCasPeerManifest,
        local_host: &str,
        route: &SharedRustCasRoute,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        let ranked = rank_peers_for_host(manifest, local_host, None);
        let mut last_digest_error: Option<CasServerError> = None;

        for (index, peer) in ranked.iter().enumerate() {
            let has_remaining = index + 1 < ranked.len();
            let endpoint = match CasPeerEndpoint::parse(&peer.cache_endpoint) {
                Ok(endpoint) => endpoint,
                Err(_) => continue,
            };
            if endpoint.validate_for_mode(self.transport_mode).is_err() {
                continue;
            }
            let fetch_result = match endpoint {
                CasPeerEndpoint::HttpTailnet { url } => {
                    let Ok((peer_addr, prefix)) = parse_peer_http_endpoint(&url) else {
                        continue;
                    };
                    self.get_shared_rust_http(SocketAddr::V4(peer_addr), &prefix, route)
                }
                CasPeerEndpoint::Iroh { endpoint_id, alpn } => {
                    let Some(transport) = &self.iroh_transport else {
                        continue;
                    };
                    transport.get_shared_rust(&endpoint_id, alpn, route)
                }
            };

            match fetch_result {
                Ok(Some(bytes)) => {
                    self.metrics.record_peer_hit(bytes.len() as u64);
                    return Ok(Some(bytes));
                }
                Ok(None) => continue,
                Err(CasServerError::Protocol(CasHttpError::DigestMismatch { expected, actual })) => {
                    self.metrics.record_blake3_rejection();
                    last_digest_error =
                        Some(CasServerError::Protocol(CasHttpError::DigestMismatch { expected, actual }));
                    if has_remaining {
                        continue;
                    }
                    break;
                }
                Err(_) => continue,
            }
        }

        self.metrics.record_miss();
        if let Some(err) = last_digest_error {
            return Err(err);
        }
        Ok(None)
    }

    fn send_request(
        &self,
        addr: SocketAddrV4,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), CasServerError> {
        let deadline = Instant::now() + self.timeout;
        let mut stream =
            TcpStream::connect_timeout(&SocketAddr::V4(addr), self.timeout).map_err(|source| CasServerError::Io {
                context: format!("connect-cas-peer:{addr}"),
                source,
            })?;
        let remaining = remaining_until_deadline(deadline, "connect-cas-peer-deadline")?;
        configure_stream_timeouts(&stream, remaining)?;

        let no_forward_hdr = if self.no_forward {
            "X-Mantle-Cas-No-Forward: 1\r\n"
        } else {
            ""
        };
        #[cfg(test)]
        let _cas_ucan_env_read_guard = if method == "PUT" && !OWNS_CAS_UCAN_ENV_WRITE_LOCK.with(std::cell::Cell::get) {
            Some(CAS_UCAN_ENV_LOCK.read().unwrap_or_else(|e| e.into_inner()))
        } else {
            None
        };
        let env_ucan_token = if method == "PUT" && self.ucan_token.is_none() {
            load_ucan_token_from_env()?
        } else {
            None
        };
        let effective_ucan = self.ucan_token.as_deref().or(env_ucan_token.as_deref());
        let auth_hdr = match (method, effective_ucan) {
            ("PUT", Some(token)) => {
                let sanitized = validate_ucan_header_token(token, "ucan-token")?;
                format!("Authorization: Ucan {sanitized}\r\n")
            }
            _ => String::new(),
        };
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{no_forward_hdr}{auth_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).map_err(|source| CasServerError::Io {
            context: format!("write-cas-request-head:{addr}"),
            source,
        })?;
        if !body.is_empty() {
            let remaining = remaining_until_deadline(deadline, "write-cas-request-body-deadline")?;
            stream.set_write_timeout(Some(remaining)).map_err(|source| CasServerError::Io {
                context: "set-write-timeout".to_string(),
                source,
            })?;
            stream.write_all(body).map_err(|source| CasServerError::Io {
                context: format!("write-cas-request-body:{addr}"),
                source,
            })?;
        }
        stream.flush().map_err(|source| CasServerError::Io {
            context: format!("flush-cas-request:{addr}"),
            source,
        })?;

        read_http_response_until_deadline(&mut stream, deadline)
    }
}

#[derive(Clone, Copy, Default)]
struct PutAuthConfig<'a> {
    put_bearer_token: Option<&'a str>,
    ucan_verifying_key: Option<&'a [u8; UCAN_ED25519_KEY_BYTES]>,
}

fn current_unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |duration| duration.as_secs())
}

fn extract_ucan_header<'a>(header_lines: &[&'a str]) -> Option<Result<&'a str, &'static str>> {
    header_lines.iter().find_map(|line| {
        let (name, val) = line.split_once(':')?;
        if !name.trim().eq_ignore_ascii_case("authorization") {
            return None;
        }
        let scheme = val.split_whitespace().next().unwrap_or("");
        if !scheme.eq_ignore_ascii_case("ucan") {
            return None;
        }
        Some(parse_ucan_authorization_header(val).ok_or("ucan-malformed-token"))
    })
}

fn authorize_put_request(
    header_lines: &[&str],
    request_path: &str,
    local_addr: SocketAddrV4,
    peer_is_loopback: bool,
    auth: PutAuthConfig<'_>,
    now_secs: u64,
) -> Result<(), (u16, &'static str, &'static str)> {
    if let Some(ucan_header) = extract_ucan_header(header_lines) {
        let token = match ucan_header {
            Ok(token) => token,
            Err(code) => return Err((401, "Unauthorized", code)),
        };
        let Some(verifying_key) = auth.ucan_verifying_key else {
            return Err((401, "Unauthorized", "ucan-verifying-key-not-configured"));
        };
        return match verify_ucan_token(token, verifying_key, UcanCapability::CasPut, request_path, now_secs) {
            Ok(_verified) => Ok(()),
            Err(err) => Err((err.http_status_code(), err.http_reason_phrase(), err.code())),
        };
    }

    if let Some(expected_token) = auth.put_bearer_token.map(str::trim).filter(|t| !t.is_empty()) {
        let provided = header_lines.iter().find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if !name.trim().eq_ignore_ascii_case("authorization") {
                return None;
            }
            let mut parts = val.trim().splitn(2, char::is_whitespace);
            let scheme = parts.next().unwrap_or("");
            let token = parts.next().map(str::trim).unwrap_or("");
            scheme.eq_ignore_ascii_case("bearer").then_some(token)
        });
        let Some(token) = provided else {
            return Err((401, "Unauthorized", "missing-bearer-token"));
        };
        if !constant_time_eq_bytes(token.as_bytes(), expected_token.as_bytes()) {
            return Err((401, "Unauthorized", "invalid-bearer-token"));
        }
        return Ok(());
    }

    if auth.ucan_verifying_key.is_some() {
        return Err((401, "Unauthorized", "missing-ucan-token"));
    }

    if !local_addr.ip().is_loopback() || !peer_is_loopback {
        return Err((403, "Forbidden", "non-loopback-put-requires-bearer-auth"));
    }
    Ok(())
}

fn handle_connection(
    stream: TcpStream,
    local_addr: SocketAddrV4,
    store: &CasDirectoryStore,
    metrics: &CasMetrics,
    transport_mode: CasTransportMode,
    read_through: Option<&CasReadThroughConfig>,
    auth: PutAuthConfig<'_>,
) -> Result<(), CasServerError> {
    handle_connection_with_timeout(
        stream,
        CasConnectionContext {
            local_addr,
            store,
            metrics,
            transport_mode,
            read_through,
            auth,
        },
        DEFAULT_IO_TIMEOUT,
    )
}

struct CasConnectionContext<'a> {
    local_addr: SocketAddrV4,
    store: &'a CasDirectoryStore,
    metrics: &'a CasMetrics,
    transport_mode: CasTransportMode,
    read_through: Option<&'a CasReadThroughConfig>,
    auth: PutAuthConfig<'a>,
}

fn handle_connection_with_timeout(
    mut stream: TcpStream,
    ctx: CasConnectionContext<'_>,
    io_timeout: Duration,
) -> Result<(), CasServerError> {
    let CasConnectionContext {
        local_addr,
        store,
        metrics,
        transport_mode,
        read_through,
        auth,
    } = ctx;
    configure_stream_timeouts(&stream, io_timeout)?;
    let peer_is_loopback = stream.peer_addr().is_ok_and(|addr| addr.ip().is_loopback());
    let deadline = Instant::now() + io_timeout;

    let (head_bytes, body_prefix) = match read_http_head(&mut stream, deadline) {
        Ok(parsed) => parsed,
        Err(CasServerError::Protocol(error)) => {
            write_error_response(&mut stream, &error)?;
            return Ok(());
        }
        Err(error) => return Err(error),
    };

    let head_str = match std::str::from_utf8(&head_bytes) {
        Ok(text) => text,
        Err(_) => {
            write_error_response(&mut stream, &CasHttpError::MalformedRequest("non-utf8-headers".to_string()))?;
            return Ok(());
        }
    };

    let mut lines = head_str.split("\r\n");
    let Some(request_line) = lines.next() else {
        write_error_response(&mut stream, &CasHttpError::MalformedRequest("empty-request".to_string()))?;
        return Ok(());
    };

    let request = match parse_cas_request_line(request_line) {
        Ok(req) => req,
        Err(error) => {
            write_error_response(&mut stream, &error)?;
            return Ok(());
        }
    };

    let header_lines: Vec<&str> = lines.collect();
    let no_forward = header_lines.iter().any(|line| {
        line.split_once(':')
            .is_some_and(|(name, val)| name.trim().eq_ignore_ascii_case("x-mantle-cas-no-forward") && val.trim() == "1")
    });
    let if_none_match_any = header_lines.iter().any(|line| {
        line.split_once(':')
            .is_some_and(|(name, val)| name.trim().eq_ignore_ascii_case("if-none-match") && val.trim() == "*")
    });
    let content_length = match parse_content_length(header_lines.iter().copied()) {
        Ok(len) => len,
        Err(error) => {
            write_error_response(&mut stream, &error)?;
            return Ok(());
        }
    };

    match request {
        CasRequest::Health => {
            let effective_mode = read_through.map_or(transport_mode, |rt| rt.client.transport_mode());
            let health = CasHealthStatus::from_snapshot(metrics.snapshot(), effective_mode);
            let body = serde_json::to_vec(&health).unwrap_or_default();
            write_http_response(&mut stream, 200, "OK", "application/json", &body)
        }
        CasRequest::Metrics => {
            let body = metrics.snapshot().render_prometheus();
            write_http_response(&mut stream, 200, "OK", PROMETHEUS_CONTENT_TYPE, body.as_bytes())
        }
        CasRequest::GetObject(id) => match store.get(&id) {
            Ok(Some(bytes)) => {
                metrics.record_local_hit(bytes.len() as u64);
                write_http_response(&mut stream, 200, "OK", "application/octet-stream", &bytes)
            }
            Ok(None) => {
                if !no_forward && let Some(rt) = read_through {
                    let plan = CasPeerLookupPlan::from_manifest_with_mode(
                        &rt.manifest,
                        &rt.local_host,
                        None,
                        id.clone(),
                        rt.client.transport_mode(),
                    );
                    match rt.client.fetch_through_plan(&plan, None) {
                        Ok(Some(bytes)) => {
                            let _ = store.put(&id, &bytes);
                            return write_http_response(&mut stream, 200, "OK", "application/octet-stream", &bytes);
                        }
                        Ok(None) | Err(CasServerError::Protocol(CasHttpError::DigestMismatch { .. })) => {
                            return write_error_response(&mut stream, &CasHttpError::NotFound(id.to_string()));
                        }
                        Err(_) => {
                            metrics.record_miss();
                            return write_error_response(&mut stream, &CasHttpError::NotFound(id.to_string()));
                        }
                    }
                }
                metrics.record_miss();
                write_error_response(&mut stream, &CasHttpError::NotFound(id.to_string()))
            }
            Err(CasServerError::Protocol(error)) => {
                if matches!(error, CasHttpError::DigestMismatch { .. }) {
                    metrics.record_blake3_rejection();
                }
                write_error_response(&mut stream, &error)
            }
            Err(error) => write_internal_error(&mut stream, &error.to_string()),
        },
        CasRequest::PutObject(id) => {
            let request_path = id.object_path();
            if let Err((status, reason, detail)) = authorize_put_request(
                &header_lines,
                &request_path,
                local_addr,
                peer_is_loopback,
                auth,
                current_unix_secs(),
            ) {
                let body = serde_json::to_vec(&ErrorBody {
                    error: "auth-rejected".to_string(),
                    detail: detail.to_string(),
                })
                .unwrap_or_default();
                return write_http_response(&mut stream, status, reason, "application/json", &body);
            }
            let Some(expected_len) = content_length else {
                write_error_response(
                    &mut stream,
                    &CasHttpError::MalformedRequest("missing-content-length".to_string()),
                )?;
                return Ok(());
            };
            if let Err(error) = validate_payload_size(expected_len) {
                write_error_response(&mut stream, &error)?;
                return Ok(());
            }
            let body = match read_exact_body(&mut stream, body_prefix, expected_len, deadline) {
                Ok(body) => body,
                Err(CasServerError::Protocol(error)) => {
                    write_error_response(&mut stream, &error)?;
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            match store.put(&id, &body) {
                Ok(()) => {
                    let response_body = serde_json::to_vec(&StoredBody {
                        status: "stored",
                        id: id.to_string(),
                        bytes: body.len(),
                    })
                    .unwrap_or_default();
                    write_http_response(&mut stream, 200, "OK", "application/json", &response_body)
                }
                Err(CasServerError::Protocol(error)) => {
                    if matches!(error, CasHttpError::DigestMismatch { .. }) {
                        metrics.record_blake3_rejection();
                    }
                    write_error_response(&mut stream, &error)
                }
                Err(error) => write_internal_error(&mut stream, &error.to_string()),
            }
        }
        CasRequest::GetSharedRust(route) => {
            if let SharedRustCasRoute::ActionLookup { ref action_id } = route {
                let mut candidates = match store.list_shared_candidates(action_id) {
                    Ok(list) => list,
                    Err(error) => return write_internal_error(&mut stream, &error.to_string()),
                };
                if !candidates.is_empty() {
                    let body = match encode_shared_lookup_json(candidates) {
                        Ok(bytes) => bytes,
                        Err(CasServerError::Protocol(err)) => return write_error_response(&mut stream, &err),
                        Err(err) => return write_internal_error(&mut stream, &err.to_string()),
                    };
                    metrics.record_local_hit(body.len() as u64);
                    return write_http_response(&mut stream, 200, "OK", route.content_type(), &body);
                }
                if !no_forward && let Some(rt) = read_through {
                    let peer_claims =
                        rt.client.fetch_shared_rust_candidates_from_peers(&rt.manifest, &rt.local_host, action_id);
                    if !peer_claims.is_empty() {
                        store.cache_shared_candidates(action_id, &peer_claims);
                        candidates.extend(peer_claims);
                        let body = match encode_shared_lookup_json(candidates) {
                            Ok(bytes) => bytes,
                            Err(CasServerError::Protocol(err)) => return write_error_response(&mut stream, &err),
                            Err(err) => return write_internal_error(&mut stream, &err.to_string()),
                        };
                        metrics.record_peer_hit(body.len() as u64);
                        return write_http_response(&mut stream, 200, "OK", route.content_type(), &body);
                    }
                }
                metrics.record_miss();
                return write_error_response(&mut stream, &CasHttpError::NotFound(route.canonical_path()));
            }

            match store.get_shared_rust(&route) {
                Ok(Some(bytes)) => {
                    metrics.record_local_hit(bytes.len() as u64);
                    write_http_response(&mut stream, 200, "OK", route.content_type(), &bytes)
                }
                Ok(None) => {
                    if !no_forward && let Some(rt) = read_through {
                        match rt.client.fetch_shared_rust_from_peers(&rt.manifest, &rt.local_host, &route) {
                            Ok(Some(bytes)) => {
                                let _ = store.put_shared_rust(&route, &bytes, false);
                                return write_http_response(&mut stream, 200, "OK", route.content_type(), &bytes);
                            }
                            Ok(None) | Err(CasServerError::Protocol(CasHttpError::DigestMismatch { .. })) => {
                                return write_error_response(
                                    &mut stream,
                                    &CasHttpError::NotFound(route.canonical_path()),
                                );
                            }
                            Err(_) => {
                                metrics.record_miss();
                                return write_error_response(
                                    &mut stream,
                                    &CasHttpError::NotFound(route.canonical_path()),
                                );
                            }
                        }
                    }
                    metrics.record_miss();
                    write_error_response(&mut stream, &CasHttpError::NotFound(route.canonical_path()))
                }
                Err(CasServerError::Protocol(error)) => {
                    if matches!(error, CasHttpError::DigestMismatch { .. }) {
                        metrics.record_blake3_rejection();
                    }
                    write_error_response(&mut stream, &error)
                }
                Err(error) => write_internal_error(&mut stream, &error.to_string()),
            }
        }
        CasRequest::PutSharedRust(route) => {
            let request_path = route.canonical_path();
            if let Err((status, reason, detail)) = authorize_put_request(
                &header_lines,
                &request_path,
                local_addr,
                peer_is_loopback,
                auth,
                current_unix_secs(),
            ) {
                let body = serde_json::to_vec(&ErrorBody {
                    error: "auth-rejected".to_string(),
                    detail: detail.to_string(),
                })
                .unwrap_or_default();
                return write_http_response(&mut stream, status, reason, "application/json", &body);
            }
            let Some(expected_len) = content_length else {
                write_error_response(
                    &mut stream,
                    &CasHttpError::MalformedRequest("missing-content-length".to_string()),
                )?;
                return Ok(());
            };
            if let Err(error) = validate_payload_size(expected_len) {
                write_error_response(&mut stream, &error)?;
                return Ok(());
            }
            let body = match read_exact_body(&mut stream, body_prefix, expected_len, deadline) {
                Ok(body) => body,
                Err(CasServerError::Protocol(error)) => {
                    write_error_response(&mut stream, &error)?;
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            match store.put_shared_rust(&route, &body, if_none_match_any) {
                Ok(()) => {
                    let response_body = serde_json::to_vec(&StoredBody {
                        status: "stored",
                        id: route.canonical_path(),
                        bytes: body.len(),
                    })
                    .unwrap_or_default();
                    write_http_response(&mut stream, 200, "OK", "application/json", &response_body)
                }
                Err(CasServerError::Protocol(error)) => {
                    if matches!(error, CasHttpError::DigestMismatch { .. }) {
                        metrics.record_blake3_rejection();
                    }
                    write_error_response(&mut stream, &error)
                }
                Err(error) => write_internal_error(&mut stream, &error.to_string()),
            }
        }
        CasRequest::GetKeyed { namespace, key } => match store.get_keyed(namespace, &key) {
            Ok(Some(bytes)) => {
                metrics.record_local_hit(bytes.len() as u64);
                write_http_response(&mut stream, 200, "OK", "application/json", &bytes)
            }
            Ok(None) => {
                metrics.record_miss();
                write_error_response(&mut stream, &CasHttpError::NotFound(namespace.canonical_path(&key)))
            }
            Err(CasServerError::Protocol(error)) => write_error_response(&mut stream, &error),
            Err(error) => write_internal_error(&mut stream, &error.to_string()),
        },
        CasRequest::PutKeyed { namespace, key } => {
            let request_path = namespace.canonical_path(&key);
            if let Err((status, reason, detail)) = authorize_put_request(
                &header_lines,
                &request_path,
                local_addr,
                peer_is_loopback,
                auth,
                current_unix_secs(),
            ) {
                let body = serde_json::to_vec(&ErrorBody {
                    error: "auth-rejected".to_string(),
                    detail: detail.to_string(),
                })
                .unwrap_or_default();
                return write_http_response(&mut stream, status, reason, "application/json", &body);
            }
            let Some(expected_len) = content_length else {
                write_error_response(
                    &mut stream,
                    &CasHttpError::MalformedRequest("missing-content-length".to_string()),
                )?;
                return Ok(());
            };
            if let Err(error) = validate_payload_size(expected_len) {
                write_error_response(&mut stream, &error)?;
                return Ok(());
            }
            let body = match read_exact_body(&mut stream, body_prefix, expected_len, deadline) {
                Ok(body) => body,
                Err(CasServerError::Protocol(error)) => {
                    write_error_response(&mut stream, &error)?;
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            match store.put_keyed(namespace, &key, &body) {
                Ok(()) => {
                    let response_body = serde_json::to_vec(&StoredBody {
                        status: "stored",
                        id: namespace.canonical_path(&key),
                        bytes: body.len(),
                    })
                    .unwrap_or_default();
                    write_http_response(&mut stream, 200, "OK", "application/json", &response_body)
                }
                Err(CasServerError::RemoteStatus { status: 409, detail }) => {
                    let response_body = serde_json::to_vec(&ErrorBody {
                        error: "conflict".to_string(),
                        detail,
                    })
                    .unwrap_or_default();
                    write_http_response(&mut stream, 409, "Conflict", "application/json", &response_body)
                }
                Err(CasServerError::Protocol(error)) => write_error_response(&mut stream, &error),
                Err(error) => write_internal_error(&mut stream, &error.to_string()),
            }
        }
        CasRequest::ExecRustcAction => write_error_response(
            &mut stream,
            &CasHttpError::TransportPolicyRejected("exec-rustc-requires-iroh-quic".to_string()),
        ),
    }
}

fn configure_stream_timeouts(stream: &TcpStream, timeout: Duration) -> Result<(), CasServerError> {
    stream.set_read_timeout(Some(timeout)).map_err(|source| CasServerError::Io {
        context: "set-read-timeout".to_string(),
        source,
    })?;
    stream.set_write_timeout(Some(timeout)).map_err(|source| CasServerError::Io {
        context: "set-write-timeout".to_string(),
        source,
    })?;
    Ok(())
}

fn remaining_until_deadline(deadline: Instant, context: &str) -> Result<Duration, CasServerError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(CasServerError::Io {
            context: context.to_string(),
            source: std::io::Error::new(std::io::ErrorKind::TimedOut, "cumulative io deadline exceeded"),
        });
    }
    Ok(remaining)
}

fn read_http_head(stream: &mut TcpStream, deadline: Instant) -> Result<(Vec<u8>, Vec<u8>), CasServerError> {
    let mut buffer = Vec::with_capacity(512);
    let mut chunk = [0_u8; 1024];

    loop {
        if let Some(pos) = find_header_terminator(&buffer) {
            let body_start = pos + HEADER_TERMINATOR.len();
            let body_prefix = buffer[body_start..].to_vec();
            buffer.truncate(pos);
            return Ok((buffer, body_prefix));
        }
        if buffer.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(CasServerError::Protocol(CasHttpError::MalformedRequest("http-headers-too-large".to_string())));
        }
        let remaining = remaining_until_deadline(deadline, "read-http-head")?;
        stream.set_read_timeout(Some(remaining)).map_err(|source| CasServerError::Io {
            context: "set-read-head-timeout".to_string(),
            source,
        })?;
        let read = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(source) => {
                return Err(CasServerError::Io {
                    context: "read-http-head".to_string(),
                    source,
                });
            }
        };
        if read == 0 {
            return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                "unexpected-eof-in-headers".to_string(),
            )));
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn find_header_terminator(bytes: &[u8]) -> Option<usize> {
    bytes.windows(HEADER_TERMINATOR.len()).position(|window| window == HEADER_TERMINATOR)
}

fn parse_content_length<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Option<usize>, CasHttpError> {
    let mut content_length: Option<usize> = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(CasHttpError::MalformedRequest("malformed-header-line".to_string()));
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let parsed = value
                .trim()
                .parse::<usize>()
                .map_err(|_| CasHttpError::MalformedRequest("invalid-content-length".to_string()))?;
            if let Some(previous) = content_length
                && previous != parsed
            {
                return Err(CasHttpError::MalformedRequest("conflicting-content-length".to_string()));
            }
            content_length = Some(parsed);
        }
    }
    Ok(content_length)
}

fn read_exact_body(
    stream: &mut TcpStream,
    mut prefix: Vec<u8>,
    expected_len: usize,
    deadline: Instant,
) -> Result<Vec<u8>, CasServerError> {
    validate_payload_size(expected_len)?;
    if prefix.len() > expected_len {
        return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
            "body-exceeds-content-length".to_string(),
        )));
    }
    if prefix.len() < expected_len {
        let mut filled = prefix.len();
        prefix.resize(expected_len, 0);
        while filled < expected_len {
            let remaining = remaining_until_deadline(deadline, "read-http-body")?;
            stream.set_read_timeout(Some(remaining)).map_err(|source| CasServerError::Io {
                context: "set-read-body-timeout".to_string(),
                source,
            })?;
            match stream.read(&mut prefix[filled..]) {
                Ok(0) => {
                    return Err(CasServerError::Io {
                        context: "read-http-body".to_string(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "unexpected EOF while reading request body",
                        ),
                    });
                }
                Ok(n) => filled += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(CasServerError::Io {
                        context: "read-http-body".to_string(),
                        source,
                    });
                }
            }
        }
    }
    assert_eq!(prefix.len(), expected_len);
    Ok(prefix)
}

#[cfg(test)]
fn read_http_response(stream: &mut TcpStream, timeout: Duration) -> Result<(u16, Vec<u8>), CasServerError> {
    read_http_response_until_deadline(stream, Instant::now() + timeout)
}

fn read_http_response_until_deadline(
    stream: &mut TcpStream,
    deadline: Instant,
) -> Result<(u16, Vec<u8>), CasServerError> {
    let (head_bytes, body_prefix) = read_http_head(stream, deadline)?;
    let head_str = std::str::from_utf8(&head_bytes)
        .map_err(|_| CasServerError::Protocol(CasHttpError::MalformedRequest("non-utf8-response-head".to_string())))?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| CasServerError::Protocol(CasHttpError::MalformedRequest("empty-response".to_string())))?;
    let status = parse_status_code(status_line)?;
    let content_length = parse_content_length(lines)?;

    let body = if let Some(expected_len) = content_length {
        read_exact_body(stream, body_prefix, expected_len, deadline)?
    } else {
        let max_bytes = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
        let mut rest = body_prefix;
        let mut chunk = [0_u8; 4096];
        loop {
            let remaining = remaining_until_deadline(deadline, "read-http-response-body")?;
            stream.set_read_timeout(Some(remaining)).map_err(|source| CasServerError::Io {
                context: "set-read-response-timeout".to_string(),
                source,
            })?;
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    rest.extend_from_slice(&chunk[..n]);
                    if u64::try_from(rest.len()).unwrap_or(u64::MAX) > max_bytes {
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(CasServerError::Io {
                        context: "read-http-response-body".to_string(),
                        source,
                    });
                }
            }
        }
        validate_payload_size(rest.len())?;
        rest
    };

    Ok((status, body))
}

fn parse_status_code(status_line: &str) -> Result<u16, CasHttpError> {
    let mut parts = status_line.split(' ');
    let version = parts.next().ok_or_else(|| CasHttpError::MalformedRequest("missing-response-version".to_string()))?;
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(CasHttpError::MalformedRequest(format!("unsupported-response-version:{version}")));
    }
    let code_str = parts.next().ok_or_else(|| CasHttpError::MalformedRequest("missing-status-code".to_string()))?;
    code_str
        .parse::<u16>()
        .map_err(|_| CasHttpError::MalformedRequest(format!("invalid-status-code:{code_str}")))
}

fn write_error_response(stream: &mut TcpStream, error: &CasHttpError) -> Result<(), CasServerError> {
    let body = serde_json::to_vec(&ErrorBody {
        error: error.error_code().to_string(),
        detail: error.to_string(),
    })
    .unwrap_or_default();
    write_http_response(stream, error.status_code(), error.reason_phrase(), "application/json", &body)
}

fn write_internal_error(stream: &mut TcpStream, detail: &str) -> Result<(), CasServerError> {
    let body = serde_json::to_vec(&ErrorBody {
        error: "internal-error".to_string(),
        detail: detail.to_string(),
    })
    .unwrap_or_default();
    write_http_response(stream, 500, "Internal Server Error", "application/json", &body)
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> Result<(), CasServerError> {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).map_err(|source| CasServerError::Io {
        context: "write-http-response-head".to_string(),
        source,
    })?;
    if !body.is_empty() {
        stream.write_all(body).map_err(|source| CasServerError::Io {
            context: "write-http-response-body".to_string(),
            source,
        })?;
    }
    stream.flush().map_err(|source| CasServerError::Io {
        context: "flush-http-response".to_string(),
        source,
    })?;
    Ok(())
}

pub(crate) fn map_error_status(status: u16, body: &[u8]) -> CasServerError {
    let bounded = &body[..body.len().min(MAX_ERROR_BODY_BYTES)];
    if let Ok(parsed) = serde_json::from_slice::<ErrorBody>(bounded) {
        let mapped = match parsed.error.as_str() {
            "digest-mismatch" => Some(CasHttpError::DigestMismatch {
                expected: parsed.detail.clone(),
                actual: "remote-rejected".to_string(),
            }),
            "invalid-object-id" => Some(CasHttpError::InvalidObjectId(parsed.detail)),
            "invalid-iroh-endpoint" => Some(CasHttpError::InvalidIrohEndpoint(parsed.detail)),
            "transport-policy-rejected" => Some(CasHttpError::TransportPolicyRejected(parsed.detail)),
            "payload-too-large" => Some(CasHttpError::PayloadTooLarge {
                size: MAX_CAS_OBJECT_BYTES.saturating_add(1),
                max: MAX_CAS_OBJECT_BYTES,
            }),
            "non-tailscale-bind" => Some(CasHttpError::NonTailscaleBind(parsed.detail)),
            "method-not-allowed" => Some(CasHttpError::MethodNotAllowed(parsed.detail)),
            "not-found" => Some(CasHttpError::NotFound(parsed.detail)),
            "precondition-failed" => Some(CasHttpError::PreconditionFailed(parsed.detail)),
            "malformed-request" => Some(CasHttpError::MalformedRequest(parsed.detail)),
            _ => None,
        };
        if let Some(err) = mapped {
            return CasServerError::Protocol(err);
        }
    }

    CasServerError::RemoteStatus {
        status,
        detail: String::from_utf8_lossy(bounded).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use crunch_rust_cache_core::fleet_peers::FLEET_CAS_PEERS_SCHEMA;
    use crunch_rust_cache_core::fleet_peers::FLEET_CAS_STORE_PREFIX;
    use crunch_rust_cache_core::fleet_peers::FLEET_CAS_TRANSPORT_TAILSCALE_ONLY;
    use crunch_rust_cache_core::fleet_peers::FleetCasPeer;
    use crunch_rust_cache_core::fleet_peers::FleetCasPeerManifest;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn loopback_put_get_tampered_missing_and_health() {
        let store_dir = TempDir::new().expect("create temp store dir");
        let bind_addr = SocketAddr::from_str("127.0.0.1:0").expect("parse loopback");
        let server = CasHttpServer::bind(bind_addr, store_dir.path().to_path_buf()).expect("bind loopback CAS server");
        let handle = server.spawn().expect("spawn CAS server");
        let addr = SocketAddr::V4(handle.local_addr());
        let client = CasHttpClient::default();

        // 1. Health check succeeds.
        client.health(addr).expect("health endpoint must return 200 OK");

        // 2. PUT valid object -> GET returns exact bytes and sharded layout exists.
        let payload = b"mantle-p3-cas-http-loopback-object-payload";
        let id = CasObjectId::from_bytes(payload);
        client.put_object(addr, &id, payload).expect("PUT valid object");

        let expected_path = store_dir.path().join("objects").join(id.shard_prefix()).join(id.as_str());
        assert!(expected_path.is_file(), "object must be stored at <store>/objects/<aa>/<64-hex>");

        let fetched = client.get_object(addr, &id).expect("GET existing object").expect("object must be present");
        assert_eq!(fetched, payload);

        // 3. Tampered PUT fails closed with 400 DigestMismatch.
        let mut tampered = b"another-payload-to-tamper".to_vec();
        let tampered_id = CasObjectId::from_bytes(&tampered);
        tampered[0] ^= 0x01;
        let put_err = client
            .put_object(addr, &tampered_id, &tampered)
            .expect_err("tampered PUT must be rejected with 400 DigestMismatch");
        assert!(
            matches!(put_err, CasServerError::Protocol(CasHttpError::DigestMismatch { .. })),
            "expected DigestMismatch, got {put_err:?}"
        );
        let tampered_path =
            store_dir.path().join("objects").join(tampered_id.shard_prefix()).join(tampered_id.as_str());
        assert!(!tampered_path.exists(), "tampered object must never be persisted");

        // 4. Missing object returns 404 (Ok(None)).
        let missing_id = CasObjectId::from_bytes(b"definitely-not-stored");
        let missing = client.get_object(addr, &missing_id).expect("GET missing object must return Ok(None) on 404");
        assert_eq!(missing, None);

        handle.shutdown();
    }

    #[test]
    fn public_bind_rejected_fail_closed_before_socket_bind() {
        let store_dir = TempDir::new().expect("create temp store dir");
        for bad in [
            "0.0.0.0:7780",
            "8.8.8.8:7780",
            "192.168.1.5:7780",
            "10.10.10.1:7780",
            "172.16.0.1:7780",
            "169.254.1.1:7780",
            "[::]:7780",
        ] {
            let addr = SocketAddr::from_str(bad).expect("parse bad bind addr");
            let err = match CasHttpServer::bind(addr, store_dir.path().to_path_buf()) {
                Ok(_) => panic!("non-Tailscale bind {bad} must fail closed"),
                Err(err) => err,
            };
            assert!(
                matches!(err, CasServerError::Protocol(CasHttpError::NonTailscaleBind(_))),
                "expected NonTailscaleBind for {bad}, got {err:?}"
            );
        }
    }

    #[test]
    fn iroh_server_and_client_accept_rfc1918_lan_and_reject_public_wildcard_link_local() {
        use ed25519_dalek::SigningKey;

        use crate::cas_iroh::CasIrohClient;
        use crate::cas_iroh::CasIrohServer;

        let store_dir = TempDir::new().expect("create temp store dir");
        let key = SigningKey::from_bytes(&[0x77_u8; 32]);
        let endpoint_id = key.verifying_key().to_bytes();
        let client = CasIrohClient::with_default_timeout().expect("create iroh client");

        for allowed in [
            "127.0.0.1:7781",
            "100.110.43.11:7781",
            "192.168.1.252:7781",
            "10.10.10.1:7781",
            "172.16.0.1:7781",
        ] {
            let addr = SocketAddr::from_str(allowed).expect("parse allowed iroh addr");
            let _server = CasIrohServer::bind(addr, store_dir.path().to_path_buf(), &key)
                .expect("private LAN, Tailscale, and loopback must be accepted by CasIrohServer::bind");
            client
                .register_peer(endpoint_id, addr)
                .expect("private LAN, Tailscale, and loopback must be accepted by CasIrohClient::register_peer");
        }

        for rejected in [
            "0.0.0.0:7781",
            "8.8.8.8:7781",
            "1.1.1.1:7781",
            "169.254.1.1:7781",
            "224.0.0.1:7781",
            "[::]:7781",
            "[::1]:7781",
        ] {
            let addr = SocketAddr::from_str(rejected).expect("parse rejected iroh addr");
            let server_err = match CasIrohServer::bind(addr, store_dir.path().to_path_buf(), &key) {
                Ok(_) => panic!("CasIrohServer::bind must reject {rejected}"),
                Err(err) => err,
            };
            assert!(
                matches!(server_err, CasServerError::Protocol(CasHttpError::NonTailscaleBind(_))),
                "expected NonTailscaleBind for {rejected}, got {server_err:?}"
            );

            let client_err = client.register_peer(endpoint_id, addr).expect_err("register_peer must reject bad addr");
            assert!(
                matches!(client_err, CasServerError::Protocol(CasHttpError::NonTailscaleBind(_))),
                "expected NonTailscaleBind for {rejected}, got {client_err:?}"
            );
        }
    }

    #[test]
    fn on_disk_corruption_fails_closed_on_get() {
        let store_dir = TempDir::new().expect("create temp store dir");
        let bind_addr = SocketAddr::from_str("127.0.0.1:0").expect("parse loopback");
        let server = CasHttpServer::bind(bind_addr, store_dir.path().to_path_buf()).expect("bind loopback CAS server");
        let object_path = server.store().object_path(&CasObjectId::from_bytes(b"clean-bytes"));
        let handle = server.spawn().expect("spawn CAS server");
        let addr = SocketAddr::V4(handle.local_addr());
        let client = CasHttpClient::default();

        let payload = b"clean-bytes";
        let id = CasObjectId::from_bytes(payload);
        client.put_object(addr, &id, payload).expect("PUT clean object");

        // Flip 1 byte directly on disk to simulate storage corruption.
        fs::write(&object_path, b"corrupt-byt").expect("corrupt stored object");

        let err = client.get_object(addr, &id).expect_err("corrupted on-disk object must fail closed on GET");
        assert!(
            matches!(err, CasServerError::Protocol(CasHttpError::DigestMismatch { .. })),
            "expected DigestMismatch on corrupted GET, got {err:?}"
        );

        handle.shutdown();
    }

    #[test]
    fn read_through_peer_lookup_plan_fetches_and_populates_local_store() {
        let peer_a_dir = TempDir::new().expect("peer a dir");
        let peer_b_dir = TempDir::new().expect("peer b dir");
        let local_dir = TempDir::new().expect("local dir");

        let server_a = CasHttpServer::bind(
            SocketAddr::from_str("127.0.0.1:0").expect("loopback"),
            peer_a_dir.path().to_path_buf(),
        )
        .expect("bind peer a")
        .spawn()
        .expect("spawn peer a");
        let server_b = CasHttpServer::bind(
            SocketAddr::from_str("127.0.0.1:0").expect("loopback"),
            peer_b_dir.path().to_path_buf(),
        )
        .expect("bind peer b")
        .spawn()
        .expect("spawn peer b");

        let client = CasHttpClient::default();
        let payload = b"shared-rlib-object-from-peer-b";
        let id = CasObjectId::from_bytes(payload);
        client.put_object(SocketAddr::V4(server_b.local_addr()), &id, payload).expect("seed peer b");

        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "local-node".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: "http://127.0.0.1:7780".to_string(),
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                    iroh_port: None,
                },
                FleetCasPeer {
                    host: "peer-a".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: format!("http://{}", server_a.local_addr()),
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                    iroh_port: None,
                },
                FleetCasPeer {
                    host: "peer-b".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: format!("http://{}", server_b.local_addr()),
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                    iroh_port: None,
                },
            ],
        };

        let plan = CasPeerLookupPlan::from_manifest(&manifest, "local-node", Some("cas-read"), id.clone());
        let local_store = CasDirectoryStore::open(local_dir.path().to_path_buf()).expect("open local store");

        let fetched = client
            .fetch_through_plan(&plan, Some(&local_store))
            .expect("read-through fetch must succeed")
            .expect("object must be found on peer-b");
        assert_eq!(fetched, payload);

        // Verify local store was populated by read-through.
        let cached_locally = local_store
            .get(&id)
            .expect("read local store")
            .expect("local store must now contain fetched object");
        assert_eq!(cached_locally, payload);

        server_a.shutdown();
        server_b.shutdown();
    }

    #[test]
    fn metrics_and_health_endpoints_report_live_counters() {
        let store_dir = TempDir::new().expect("create temp store dir");
        let bind_addr = SocketAddr::from_str("127.0.0.1:0").expect("parse loopback");
        let server =
            CasHttpServer::bind_with_mode(bind_addr, store_dir.path().to_path_buf(), CasTransportMode::DualStack)
                .expect("bind loopback CAS server");
        let handle = server.spawn().expect("spawn CAS server");
        let addr = SocketAddr::V4(handle.local_addr());
        let client = CasHttpClient::default();

        // Initial health check reports zeroed counters and transport mode.
        let initial = client.health_status(addr).expect("initial health status");
        assert_eq!(initial.status, "ok");
        assert_eq!(initial.service, "mantle-cas-http");
        assert_eq!(initial.hits, 0);
        assert_eq!(initial.misses, 0);
        assert_eq!(initial.blake3_rejections, 0);
        assert_eq!(initial.peer_hit_rate_permille, 0);
        assert_eq!(initial.transport_mode, CasTransportMode::DualStack);

        // PUT valid object + GET hit.
        let payload = b"mantle-metrics-live-counter-payload";
        let id = CasObjectId::from_bytes(payload);
        client.put_object(addr, &id, payload).expect("PUT valid object");
        let fetched = client.get_object(addr, &id).expect("GET hit").expect("present");
        assert_eq!(fetched, payload);

        // GET missing object -> miss.
        let missing_id = CasObjectId::from_bytes(b"missing-object");
        assert_eq!(client.get_object(addr, &missing_id).expect("GET 404"), None);

        // PUT tampered object -> BLAKE3 rejection.
        let mut tampered = b"tampered-metrics-payload".to_vec();
        let tampered_id = CasObjectId::from_bytes(&tampered);
        tampered[0] ^= 0x01;
        let _ = client.put_object(addr, &tampered_id, &tampered).expect_err("tampered PUT rejected");

        // Verify both /v1/cas/metrics and /metrics return identical Prometheus text.
        let v1_metrics = client.metrics_text(addr).expect("GET /v1/cas/metrics");
        let root_metrics = client.prometheus_metrics_text(addr).expect("GET /metrics");
        assert_eq!(v1_metrics, root_metrics);
        assert!(v1_metrics.contains("mantle_cas_hits_total 1\n"));
        assert!(v1_metrics.contains("mantle_cas_peer_hits_total 0\n"));
        assert!(v1_metrics.contains("mantle_cas_misses_total 1\n"));
        assert!(v1_metrics.contains("mantle_cas_blake3_rejections_total 1\n"));
        assert!(v1_metrics.contains(&format!("mantle_cas_bytes_served_total {}\n", payload.len())));
        assert!(v1_metrics.contains("mantle_cas_peer_hit_rate_permille 0\n"));

        // Verify /v1/cas/health reflects the same live counters.
        let health = client.health_status(addr).expect("updated health status");
        assert_eq!(health.hits, 1);
        assert_eq!(health.misses, 1);
        assert_eq!(health.blake3_rejections, 1);
        assert_eq!(health.bytes_served, payload.len() as u64);
        assert_eq!(health.peer_hit_rate_permille, 0);
        assert_eq!(health.transport_mode, CasTransportMode::DualStack);

        handle.shutdown();
    }

    #[test]
    fn read_through_fails_over_on_peer_blake3_corruption_and_records_metrics() {
        let peer_a_dir = TempDir::new().expect("peer a dir");
        let peer_b_dir = TempDir::new().expect("peer b dir");
        let local_dir = TempDir::new().expect("local dir");

        let server_a = CasHttpServer::bind(
            SocketAddr::from_str("127.0.0.1:0").expect("loopback"),
            peer_a_dir.path().to_path_buf(),
        )
        .expect("bind peer a");
        let payload = b"verified-rlib-object-from-healthy-peer-b";
        let id = CasObjectId::from_bytes(payload);
        let corrupt_path_a = server_a.store().object_path(&id);
        let handle_a = server_a.spawn().expect("spawn peer a");

        let handle_b = CasHttpServer::bind(
            SocketAddr::from_str("127.0.0.1:0").expect("loopback"),
            peer_b_dir.path().to_path_buf(),
        )
        .expect("bind peer b")
        .spawn()
        .expect("spawn peer b");

        let seed_client = CasHttpClient::default();
        seed_client.put_object(SocketAddr::V4(handle_a.local_addr()), &id, payload).expect("seed peer a");
        // Corrupt peer-a on disk so GET from peer-a returns 400 DigestMismatch.
        fs::write(&corrupt_path_a, b"corrupted-bytes-on-peer-a").expect("corrupt peer a");
        seed_client.put_object(SocketAddr::V4(handle_b.local_addr()), &id, payload).expect("seed peer b");

        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "local-node".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: "http://127.0.0.1:7780".to_string(),
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                    iroh_port: None,
                },
                FleetCasPeer {
                    host: "peer-a".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: format!("http://{}", handle_a.local_addr()),
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                    iroh_port: None,
                },
                FleetCasPeer {
                    host: "peer-b".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: format!("http://{}", handle_b.local_addr()),
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                    iroh_port: None,
                },
            ],
        };

        let plan = CasPeerLookupPlan::from_manifest(&manifest, "local-node", None, id.clone());
        let local_store = CasDirectoryStore::open(local_dir.path().to_path_buf()).expect("open local store");
        let client = CasHttpClient::default();

        let fetched = client
            .fetch_through_plan(&plan, Some(&local_store))
            .expect("must fail over from corrupt peer-a to healthy peer-b")
            .expect("object must be found on peer-b");
        assert_eq!(fetched, payload);

        let snap = client.metrics().snapshot();
        assert_eq!(snap.local_hits, 0);
        assert_eq!(snap.peer_hits, 1);
        assert_eq!(snap.misses, 0);
        assert_eq!(snap.blake3_rejections, 1);
        assert_eq!(snap.bytes_served, payload.len() as u64);
        assert_eq!(snap.peer_hit_rate_permille(), 1_000);

        // Second lookup hits local_store directly.
        let cached = client.fetch_through_plan(&plan, Some(&local_store)).expect("local hit").expect("cached locally");
        assert_eq!(cached, payload);
        assert_eq!(client.metrics().snapshot().local_hits, 1);

        handle_a.shutdown();
        handle_b.shutdown();
    }

    #[test]
    fn dual_stack_manifest_with_iroh_and_http_peers_loads_and_enforces_mode() {
        use crunch_rust_cache_core::fleet_peers::FLEET_CAS_TRANSPORT_DUAL_STACK;
        use crunch_rust_cache_core::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY;
        use crunch_rust_cache_core::fleet_peers::parse_fleet_cas_peers_json;

        let peer_http_dir = TempDir::new().expect("http peer dir");
        let handle_http = CasHttpServer::bind(
            SocketAddr::from_str("127.0.0.1:0").expect("loopback"),
            peer_http_dir.path().to_path_buf(),
        )
        .expect("bind http peer")
        .spawn()
        .expect("spawn http peer");

        let payload = b"dual-stack-iroh-and-http-peer-payload";
        let id = CasObjectId::from_bytes(payload);
        CasHttpClient::default()
            .put_object(SocketAddr::V4(handle_http.local_addr()), &id, payload)
            .expect("seed http peer");

        let iroh_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let manifest_json = format!(
            r#"{{
                "schema": "{FLEET_CAS_PEERS_SCHEMA}",
                "store_prefix": "{FLEET_CAS_STORE_PREFIX}",
                "transport": "{FLEET_CAS_TRANSPORT_DUAL_STACK}",
                "peers": [
                    {{
                        "host": "local-node",
                        "address": "127.0.0.1",
                        "cache_endpoint": "http://127.0.0.1:7780",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "{FLEET_CAS_TRANSPORT_TAILSCALE_ONLY}"
                    }},
                    {{
                        "host": "peer-a-iroh",
                        "address": "{iroh_hex}",
                        "cache_endpoint": "iroh://{iroh_hex}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "{FLEET_CAS_TRANSPORT_IROH_ONLY}"
                    }},
                    {{
                        "host": "peer-b-http",
                        "address": "127.0.0.1",
                        "cache_endpoint": "http://{}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "{FLEET_CAS_TRANSPORT_TAILSCALE_ONLY}"
                    }}
                ]
            }}"#,
            handle_http.local_addr()
        );
        let manifest = parse_fleet_cas_peers_json(manifest_json.as_bytes())
            .expect("dual-stack manifest with iroh:// and http:// peers must parse");

        // DualStack client parses iroh:// peer cleanly and fails over to http:// peer.
        let plan_dual = CasPeerLookupPlan::from_manifest(&manifest, "local-node", None, id.clone());
        let dual_client = CasHttpClient::default();
        let fetched = dual_client
            .fetch_through_plan(&plan_dual, None)
            .expect("dual-stack fetch succeeds")
            .expect("hits http peer after iroh peer failover");
        assert_eq!(fetched, payload);
        assert_eq!(dual_client.metrics().snapshot().peer_hits, 1);

        // IrohOnly client refuses HTTP peers fail-closed (never hits handle_http).
        let iroh_only_client = CasHttpClient::default().with_transport_mode(CasTransportMode::IrohOnly);
        let miss = iroh_only_client
            .fetch_through_plan(&plan_dual, None)
            .expect("iroh-only fetch returns Ok(None) without hitting HTTP peer");
        assert_eq!(miss, None);
        assert_eq!(iroh_only_client.metrics().snapshot().peer_hits, 0);
        assert_eq!(iroh_only_client.metrics().snapshot().misses, 1);

        // Direct HTTP/TCP socket methods also fail closed in IrohOnly mode.
        let http_addr = SocketAddr::V4(handle_http.local_addr());
        assert!(matches!(
            iroh_only_client.health(http_addr),
            Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(_)))
        ));
        assert!(matches!(
            iroh_only_client.health_status(http_addr),
            Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(_)))
        ));
        assert!(matches!(
            iroh_only_client.metrics_text(http_addr),
            Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(_)))
        ));
        assert!(matches!(
            iroh_only_client.prometheus_metrics_text(http_addr),
            Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(_)))
        ));
        assert!(matches!(
            iroh_only_client.put_object(http_addr, &id, payload),
            Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(_)))
        ));
        assert!(matches!(
            iroh_only_client.get_object(http_addr, &id),
            Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(_)))
        ));

        handle_http.shutdown();
    }

    #[test]
    fn iroh_only_mode_rejects_http_tcp_server_bind_fail_closed() {
        let store_dir = TempDir::new().expect("create temp store dir");
        for addr_str in ["127.0.0.1:0", "100.64.0.10:7780"] {
            let addr = SocketAddr::from_str(addr_str).expect("parse addr");
            let err =
                match CasHttpServer::bind_with_mode(addr, store_dir.path().to_path_buf(), CasTransportMode::IrohOnly) {
                    Ok(_) => panic!("IrohOnly mode must refuse binding TCP listener {addr_str}"),
                    Err(err) => err,
                };
            assert!(
                matches!(err, CasServerError::Protocol(CasHttpError::TransportPolicyRejected(_))),
                "expected TransportPolicyRejected for {addr_str}, got {err:?}"
            );
        }
    }

    #[test]
    fn iroh_quic_serve_and_fetch_through_plan_records_metrics_and_verifies_blake3() {
        use crunch_rust_cache_core::cas_http::IROH_CAS_ALPN;
        use crunch_rust_cache_core::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY;
        use ed25519_dalek::SigningKey;

        use crate::cas_iroh::CasIrohClient;
        use crate::cas_iroh::CasIrohServer;

        let peer_dir = TempDir::new().expect("iroh peer dir");
        let local_dir = TempDir::new().expect("local dir");

        let peer_key = SigningKey::from_bytes(&[0x11_u8; 32]);
        let server = CasIrohServer::bind(
            SocketAddr::from_str("127.0.0.1:0").expect("loopback"),
            peer_dir.path().to_path_buf(),
            &peer_key,
        )
        .expect("bind iroh server")
        .spawn()
        .expect("spawn iroh server");

        let iroh_client = Arc::new(CasIrohClient::with_default_timeout().expect("create iroh client"));
        iroh_client
            .register_peer(server.endpoint_id(), SocketAddr::V4(server.local_addr()))
            .expect("register iroh peer");

        let payload = b"mantle-wave3-real-iroh-quic-blake3-verified-cas-object";
        let id = CasObjectId::from_bytes(payload);
        iroh_client
            .put_object(&server.endpoint_id(), IROH_CAS_ALPN, &id, payload)
            .expect("PUT object over real QUIC /onix/mantle-cas/1");

        let health = iroh_client.health_status(&server.endpoint_id()).expect("GET health over QUIC");
        assert_eq!(health.status, "ok");
        assert_eq!(health.transport_mode, CasTransportMode::IrohOnly);

        let local_key = SigningKey::from_bytes(&[0x01_u8; 32]);
        let local_uri = crate::cas_iroh::format_iroh_uri(&local_key.verifying_key().to_bytes());
        let peer_uri = server.iroh_uri();
        let peer_hex = peer_uri.strip_prefix("iroh://").expect("iroh prefix").to_string();
        let local_hex = local_uri.strip_prefix("iroh://").expect("iroh prefix").to_string();

        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "local-node".to_string(),
                    address: local_hex,
                    cache_endpoint: local_uri,
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: None,
                },
                FleetCasPeer {
                    host: "peer-iroh-a".to_string(),
                    address: peer_hex,
                    cache_endpoint: peer_uri,
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: None,
                },
            ],
        };

        let plan = CasPeerLookupPlan::from_manifest_with_mode(
            &manifest,
            "local-node",
            Some("cas-read"),
            id.clone(),
            CasTransportMode::IrohOnly,
        );
        let local_store = CasDirectoryStore::open(local_dir.path().to_path_buf()).expect("open local store");
        let client = CasHttpClient::default()
            .with_transport_mode(CasTransportMode::IrohOnly)
            .with_iroh_transport(iroh_client);

        let fetched = client
            .fetch_through_plan(&plan, Some(&local_store))
            .expect("fetch over Iroh QUIC must succeed")
            .expect("object must be found on iroh peer");
        assert_eq!(fetched, payload);

        let snap = client.metrics().snapshot();
        assert_eq!(snap.local_hits, 0);
        assert_eq!(snap.peer_hits, 1);
        assert_eq!(snap.misses, 0);
        assert_eq!(snap.blake3_rejections, 0);
        assert_eq!(snap.bytes_served, payload.len() as u64);

        let cached = local_store
            .get(&id)
            .expect("read local store")
            .expect("local store must be populated after Iroh hit");
        assert_eq!(cached, payload);

        server.shutdown();
    }

    #[test]
    fn iroh_quic_corrupted_payload_increments_blake3_rejections_and_fails_over_to_healthy_peer() {
        use crunch_rust_cache_core::cas_http::IROH_CAS_ALPN;
        use crunch_rust_cache_core::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY;
        use ed25519_dalek::SigningKey;

        use crate::cas_iroh::CasIrohClient;
        use crate::cas_iroh::CasIrohServer;

        let peer_a_dir = TempDir::new().expect("iroh peer a dir");
        let peer_b_dir = TempDir::new().expect("iroh peer b dir");
        let local_dir = TempDir::new().expect("local dir");

        let payload = b"mantle-wave3-healthy-iroh-peer-b-object-bytes";
        let id = CasObjectId::from_bytes(payload);

        let key_a = SigningKey::from_bytes(&[0x22_u8; 32]);
        let server_a_unspawned = CasIrohServer::bind(
            SocketAddr::from_str("127.0.0.1:0").expect("loopback"),
            peer_a_dir.path().to_path_buf(),
            &key_a,
        )
        .expect("bind iroh peer a");
        let corrupt_path_a = server_a_unspawned.store().object_path(&id);
        let server_a = server_a_unspawned.spawn().expect("spawn iroh peer a");

        let key_b = SigningKey::from_bytes(&[0x33_u8; 32]);
        let server_b = CasIrohServer::bind(
            SocketAddr::from_str("127.0.0.1:0").expect("loopback"),
            peer_b_dir.path().to_path_buf(),
            &key_b,
        )
        .expect("bind iroh peer b")
        .spawn()
        .expect("spawn iroh peer b");

        let iroh_client = Arc::new(CasIrohClient::with_default_timeout().expect("create iroh client"));
        iroh_client
            .register_peer(server_a.endpoint_id(), SocketAddr::V4(server_a.local_addr()))
            .expect("register iroh peer a");
        iroh_client
            .register_peer(server_b.endpoint_id(), SocketAddr::V4(server_b.local_addr()))
            .expect("register iroh peer b");

        iroh_client
            .put_object(&server_a.endpoint_id(), IROH_CAS_ALPN, &id, payload)
            .expect("seed iroh peer a");
        // Corrupt peer-a's stored object on disk so QUIC GET fails BLAKE3 verification.
        fs::write(&corrupt_path_a, b"corrupted-iroh-peer-a-payload").expect("corrupt peer a");
        iroh_client
            .put_object(&server_b.endpoint_id(), IROH_CAS_ALPN, &id, payload)
            .expect("seed iroh peer b");

        let local_key = SigningKey::from_bytes(&[0x01_u8; 32]);
        let local_uri = crate::cas_iroh::format_iroh_uri(&local_key.verifying_key().to_bytes());
        let peer_a_uri = server_a.iroh_uri();
        let peer_b_uri = server_b.iroh_uri();

        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "local-node".to_string(),
                    address: local_uri.strip_prefix("iroh://").expect("prefix").to_string(),
                    cache_endpoint: local_uri,
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: None,
                },
                FleetCasPeer {
                    host: "peer-iroh-a".to_string(),
                    address: peer_a_uri.strip_prefix("iroh://").expect("prefix").to_string(),
                    cache_endpoint: peer_a_uri,
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: None,
                },
                FleetCasPeer {
                    host: "peer-iroh-b".to_string(),
                    address: peer_b_uri.strip_prefix("iroh://").expect("prefix").to_string(),
                    cache_endpoint: peer_b_uri,
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: None,
                },
            ],
        };

        let plan = CasPeerLookupPlan::from_manifest_with_mode(
            &manifest,
            "local-node",
            None,
            id.clone(),
            CasTransportMode::IrohOnly,
        );
        let local_store = CasDirectoryStore::open(local_dir.path().to_path_buf()).expect("open local store");
        let client = CasHttpClient::default()
            .with_transport_mode(CasTransportMode::IrohOnly)
            .with_iroh_transport(iroh_client);

        let fetched = client
            .fetch_through_plan(&plan, Some(&local_store))
            .expect("must fail over from corrupt iroh peer-a to healthy iroh peer-b")
            .expect("object must be found on iroh peer-b");
        assert_eq!(fetched, payload);

        let snap = client.metrics().snapshot();
        assert_eq!(snap.local_hits, 0);
        assert_eq!(snap.peer_hits, 1);
        assert_eq!(snap.misses, 0);
        assert_eq!(snap.blake3_rejections, 1);
        assert_eq!(snap.bytes_served, payload.len() as u64);

        server_a.shutdown();
        server_b.shutdown();
    }

    #[test]
    fn iroh_quic_rejects_mismatched_ed25519_peer_identity_fail_closed() {
        use crunch_rust_cache_core::cas_http::IROH_CAS_ALPN;
        use ed25519_dalek::SigningKey;

        use crate::cas_iroh::CasIrohClient;
        use crate::cas_iroh::CasIrohServer;

        let peer_dir = TempDir::new().expect("iroh peer dir");
        let actual_key = SigningKey::from_bytes(&[0x44_u8; 32]);
        let wrong_key = SigningKey::from_bytes(&[0x55_u8; 32]);

        let server = CasIrohServer::bind(
            SocketAddr::from_str("127.0.0.1:0").expect("loopback"),
            peer_dir.path().to_path_buf(),
            &actual_key,
        )
        .expect("bind iroh server")
        .spawn()
        .expect("spawn iroh server");

        let wrong_endpoint_id = wrong_key.verifying_key().to_bytes();
        let iroh_client = CasIrohClient::with_default_timeout().expect("create iroh client");
        iroh_client
            .register_peer(wrong_endpoint_id, SocketAddr::V4(server.local_addr()))
            .expect("register wrong id");

        let id = CasObjectId::from_bytes(b"identity-pinning-check");
        let err = iroh_client
            .get_object(&wrong_endpoint_id, IROH_CAS_ALPN, &id)
            .expect_err("TLS 1.3 handshake must fail closed on Ed25519 endpoint ID mismatch");
        assert!(matches!(err, CasServerError::Io { .. }), "expected TLS handshake IO error, got {err:?}");

        server.shutdown();
    }

    #[test]
    fn http_server_read_through_fetches_peer_caches_locally_and_prevents_loops() {
        let local_dir = TempDir::new().expect("local dir");
        let peer_dir = TempDir::new().expect("peer dir");

        let peer_server =
            CasHttpServer::bind(SocketAddr::from_str("127.0.0.1:0").expect("loopback"), peer_dir.path().to_path_buf())
                .expect("bind peer")
                .spawn()
                .expect("spawn peer");

        let payload = b"wave8-read-through-blake3-verified-payload".to_vec();
        let id = CasObjectId::from_bytes(&payload);
        let missing_id = CasObjectId::from_bytes(b"definitely-not-anywhere");

        let seed_client = CasHttpClient::default();
        seed_client.put_object(SocketAddr::V4(peer_server.local_addr()), &id, &payload).expect("seed peer");

        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: "tailscale-http".to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "local-node".to_string(),
                    address: "127.0.0.1:1".to_string(),
                    cache_endpoint: "http://127.0.0.1:1".to_string(),
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: "tailscale-http".to_string(),
                    iroh_port: None,
                },
                FleetCasPeer {
                    host: "peer-node".to_string(),
                    address: peer_server.local_addr().to_string(),
                    cache_endpoint: format!("http://{}", peer_server.local_addr()),
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: "tailscale-http".to_string(),
                    iroh_port: None,
                },
            ],
        };

        let local_server =
            CasHttpServer::bind(SocketAddr::from_str("127.0.0.1:0").expect("loopback"), local_dir.path().to_path_buf())
                .expect("bind local")
                .with_read_through(manifest, "local-node".to_string())
                .expect("configure read-through")
                .spawn()
                .expect("spawn local");

        let client = CasHttpClient::default();
        let fetched = client
            .get_object(SocketAddr::V4(local_server.local_addr()), &id)
            .expect("read-through GET")
            .expect("must find object via peer");
        assert_eq!(fetched, payload);

        let snap = local_server.metrics().snapshot();
        assert_eq!(snap.peer_hits, 1);
        assert_eq!(snap.misses, 0);
        assert_eq!(snap.peer_hit_rate_permille(), 1000);

        // Second fetch must hit local store without incrementing peer_hits.
        let cached = client
            .get_object(SocketAddr::V4(local_server.local_addr()), &id)
            .expect("cached local GET")
            .expect("must hit local store");
        assert_eq!(cached, payload);
        let snap2 = local_server.metrics().snapshot();
        assert_eq!(snap2.local_hits, 1);
        assert_eq!(snap2.peer_hits, 1);

        // Missing object returns None cleanly (loop-guarded by X-Mantle-Cas-No-Forward) and records 1 miss.
        let absent = client.get_object(SocketAddr::V4(local_server.local_addr()), &missing_id).expect("missing GET");
        assert!(absent.is_none());
        let snap3 = local_server.metrics().snapshot();
        assert_eq!(snap3.misses, 1);

        local_server.shutdown();
        peer_server.shutdown();
    }

    #[test]
    fn http_server_iroh_only_read_through_fetches_over_quic_caches_locally_and_reports_metrics() {
        use crunch_rust_cache_core::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY;
        use crunch_rust_cache_core::fleet_peers::parse_fleet_cas_peers_json;

        use crate::cas_iroh::CasIrohClient;
        use crate::cas_iroh::CasIrohServer;
        use crate::cas_iroh::load_or_generate_iroh_signing_key;

        let dir_a = TempDir::new().expect("server a dir");
        let dir_b = TempDir::new().expect("server b dir");
        let key_a_path = dir_a.path().join("host-a.iroh.key");
        let key_b_path = dir_b.path().join("host-b.iroh.key");

        let key_a = load_or_generate_iroh_signing_key(Some(&key_a_path)).expect("generate key a");
        let key_b = load_or_generate_iroh_signing_key(Some(&key_b_path)).expect("generate key b");

        // Seed BLAKE3 object directly into Server A's local store.
        let payload = b"wave9-end-to-end-iroh-only-quic-read-through-blake3-verified-payload".to_vec();
        let id = CasObjectId::from_bytes(&payload);
        let store_a = CasDirectoryStore::open(dir_a.path().to_path_buf()).expect("open store a");
        store_a.put(&id, &payload).expect("seed object on server a");

        // Start Server A: Ed25519-pinned QUIC CAS server on 127.0.0.1:0.
        let server_a = CasIrohServer::bind(
            SocketAddr::from_str("127.0.0.1:0").expect("loopback"),
            dir_a.path().to_path_buf(),
            &key_a,
        )
        .expect("bind server a iroh")
        .spawn()
        .expect("spawn server a iroh");
        let server_a_iroh_port = server_a.local_addr().port();

        // Build and strictly validate an iroh-only FleetCasPeerManifest referencing Server A.
        let host_b_uri = crate::cas_iroh::format_iroh_uri(&key_b.verifying_key().to_bytes());
        let manifest_json = format!(
            r#"{{
                "schema": "{FLEET_CAS_PEERS_SCHEMA}",
                "store_prefix": "{FLEET_CAS_STORE_PREFIX}",
                "transport": "{FLEET_CAS_TRANSPORT_IROH_ONLY}",
                "peers": [
                    {{
                        "host": "host-a",
                        "address": "127.0.0.1",
                        "cache_endpoint": "{}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "{FLEET_CAS_TRANSPORT_IROH_ONLY}",
                        "iroh_port": {server_a_iroh_port}
                    }},
                    {{
                        "host": "host-b",
                        "address": "127.0.0.1",
                        "cache_endpoint": "{host_b_uri}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "{FLEET_CAS_TRANSPORT_IROH_ONLY}",
                        "iroh_port": 7781
                    }}
                ]
            }}"#,
            server_a.iroh_uri()
        );
        let manifest = parse_fleet_cas_peers_json(manifest_json.as_bytes())
            .expect("iroh-only manifest with loopback address and iroh_port must validate");

        // Start Server B: loopback HTTP server with iroh-only read-through + companion CasIrohServer
        // sharing the exact same Arc<CasMetrics>.
        let server_b_http =
            CasHttpServer::bind(SocketAddr::from_str("127.0.0.1:0").expect("loopback"), dir_b.path().to_path_buf())
                .expect("bind server b loopback http")
                .with_read_through(manifest, "host-b".to_string())
                .expect("wire iroh-only read-through on server b");
        let shared_metrics_b = Arc::clone(server_b_http.metrics());
        let server_b_iroh = CasIrohServer::bind_with_metrics(
            SocketAddr::from_str("127.0.0.1:0").expect("loopback"),
            dir_b.path().to_path_buf(),
            &key_b,
            shared_metrics_b,
        )
        .expect("bind server b iroh with shared metrics")
        .spawn()
        .expect("spawn server b iroh");
        let server_b_http = server_b_http.spawn().expect("spawn server b http");

        let http_addr_b = SocketAddr::V4(server_b_http.local_addr());
        let local_client = CasHttpClient::default();

        // 1. HTTP GET on Server B misses local store -> fetches from Server A over real Ed25519-pinned
        //    QUIC, verifies BLAKE3, persists locally, and returns 200 OK with exact bytes.
        let fetched = local_client
            .get_object(http_addr_b, &id)
            .expect("HTTP GET on server b must succeed via Iroh QUIC read-through")
            .expect("object must be returned");
        assert_eq!(fetched, payload);

        // 2. Verify Prometheus metrics on both /v1/cas/metrics and /metrics.
        let v1_metrics = local_client.metrics_text(http_addr_b).expect("GET /v1/cas/metrics");
        let root_metrics = local_client.prometheus_metrics_text(http_addr_b).expect("GET /metrics");
        assert_eq!(v1_metrics, root_metrics);
        assert!(v1_metrics.contains("mantle_cas_hits_total 1\n"), "metrics:\n{v1_metrics}");
        assert!(v1_metrics.contains("mantle_cas_peer_hits_total 1\n"), "metrics:\n{v1_metrics}");
        assert!(v1_metrics.contains("mantle_cas_misses_total 0\n"), "metrics:\n{v1_metrics}");
        assert!(v1_metrics.contains("mantle_cas_peer_hit_rate_permille 1000\n"), "metrics:\n{v1_metrics}");
        assert!(
            v1_metrics.contains(&format!("mantle_cas_bytes_served_total {}\n", payload.len())),
            "metrics:\n{v1_metrics}"
        );

        // 3. Verify /v1/cas/health reports iroh-only transport mode and matching counters.
        let health = local_client.health_status(http_addr_b).expect("GET /v1/cas/health");
        assert_eq!(health.transport_mode, CasTransportMode::IrohOnly);
        assert_eq!(health.peer_hits, 1);
        assert_eq!(health.misses, 0);
        assert_eq!(health.peer_hit_rate_permille, 1000);

        // 4. Verify Server B's companion CasIrohServer shares the exact same Arc<CasMetrics>.
        let probe_iroh = CasIrohClient::with_default_timeout().expect("iroh probe client");
        probe_iroh
            .register_peer(server_b_iroh.endpoint_id(), SocketAddr::V4(server_b_iroh.local_addr()))
            .expect("register server b iroh");
        let quic_metrics = probe_iroh
            .metrics_text(&server_b_iroh.endpoint_id())
            .expect("GET /v1/cas/metrics over QUIC on server b");
        assert_eq!(quic_metrics, v1_metrics);

        // 5. Shut down Server A, then verify Server B persisted the object locally and serves it with
        //    local_hits=1.
        server_a.shutdown();
        let cached = local_client
            .get_object(http_addr_b, &id)
            .expect("second GET must hit local store")
            .expect("persisted object must be present locally");
        assert_eq!(cached, payload);
        let snap_after_local = server_b_http.metrics().snapshot();
        assert_eq!(snap_after_local.local_hits, 1);
        assert_eq!(snap_after_local.peer_hits, 1);
        assert_eq!(snap_after_local.misses, 0);

        // 6. Missing object returns 404 (None) and records 1 miss.
        let missing_id = CasObjectId::from_bytes(b"wave9-missing-object");
        assert_eq!(local_client.get_object(http_addr_b, &missing_id).expect("missing GET"), None);
        assert_eq!(server_b_http.metrics().snapshot().misses, 1);

        server_b_iroh.shutdown();
        server_b_http.shutdown();
    }

    #[tokio::test]
    async fn shared_rust_cache_two_node_iroh_quic_publish_and_verified_restore_e2e() {
        use std::collections::BTreeMap;

        use crunch_rust_cache_core::LocalCachePolicy;
        use crunch_rust_cache_core::RustBuildFact;
        use crunch_rust_cache_core::RustSemanticArgument;
        use crunch_rust_cache_core::RustUnitActionInput;
        use crunch_rust_cache_core::canonical_rust_action;
        use crunch_rust_cache_core::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY;
        use crunch_rust_cache_core::shared::RustResultProducerIdentity;
        use crunch_rust_cache_core::shared::RustResultTrustPolicy;
        use crunch_rust_cache_core::shared::SHARED_RUST_TRUST_POLICY_SCHEMA;
        use crunch_rust_cache_core::shared::TrustedRustResultKey;
        use ed25519_dalek::SigningKey;
        use snix_castore::blobservice::BlobService;
        use snix_castore::blobservice::MemoryBlobService;
        use snix_castore::directoryservice::DirectoryService;
        use snix_castore::directoryservice::RedbDirectoryService;
        use snix_castore::directoryservice::RedbDirectoryServiceConfig;

        use crate::PublishRequest;
        use crate::RustCache;
        use crate::cas_iroh::CasIrohServer;
        use crate::shared::HttpRustResultSource;
        use crate::shared::RustResultSource;
        use crate::shared::SHARED_CACHE_HIT;
        use crate::shared::SharedPublishRequest;
        use crate::shared::SharedRestoreRequest;
        use crate::shared::SharedRustCachePolicy;

        let root = TempDir::new().expect("tempdir");

        // 1. Start Host A (`aspen1`): loopback HTTP + real Ed25519-pinned Iroh QUIC server.
        let key_a = SigningKey::from_bytes(&[0x31_u8; 32]);
        let cas_dir_a = root.path().join("cas-a");
        let server_a_http = CasHttpServer::bind(SocketAddr::from_str("127.0.0.1:0").unwrap(), cas_dir_a.clone())
            .expect("bind host a http");
        let server_a_iroh = CasIrohServer::bind_with_metrics(
            SocketAddr::from_str("127.0.0.1:0").unwrap(),
            cas_dir_a.clone(),
            &key_a,
            Arc::clone(server_a_http.metrics()),
        )
        .expect("bind host a iroh")
        .spawn()
        .expect("spawn host a iroh");
        let handle_a_http = server_a_http.spawn().expect("spawn host a http");

        // 2. Start Host B (`aspen2`): loopback HTTP with iroh-only read-through to Host A!
        let key_b = SigningKey::from_bytes(&[0x32_u8; 32]);
        let cas_dir_b = root.path().join("cas-b");
        let iroh_b = CasIrohServer::bind(SocketAddr::from_str("127.0.0.1:0").unwrap(), cas_dir_b.clone(), &key_b)
            .expect("bind host b iroh")
            .spawn()
            .expect("spawn host b iroh");

        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "aspen1".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: server_a_iroh.iroh_uri(),
                    iroh_port: Some(server_a_iroh.local_addr().port()),
                    role: "worker".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                },
                FleetCasPeer {
                    host: "aspen2".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: iroh_b.iroh_uri(),
                    iroh_port: Some(iroh_b.local_addr().port()),
                    role: "worker".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                },
            ],
        };
        let handle_b_http = CasHttpServer::bind(SocketAddr::from_str("127.0.0.1:0").unwrap(), cas_dir_b.clone())
            .expect("bind host b http")
            .with_read_through(manifest, "aspen2".to_string())
            .expect("wire iroh read-through on host b")
            .spawn()
            .expect("spawn host b http");

        // 3. Build local RustCache instances for Host A (producer) and Host B (consumer).
        let open_cache = |dir: PathBuf| async move {
            fs::create_dir_all(&dir).unwrap();
            let blobs: Arc<dyn BlobService> = Arc::new(MemoryBlobService::default());
            let dirs: Arc<dyn DirectoryService> = Arc::new(
                RedbDirectoryService::new("shared-p2p-test".to_string(), RedbDirectoryServiceConfig {
                    path: Some(dir.join("dirs.redb")),
                    ..Default::default()
                })
                .await
                .unwrap(),
            );
            RustCache::new(dir.join("cache"), blobs, dirs).unwrap()
        };
        let cache_a = open_cache(root.path().join("rust-cache-a")).await;
        let cache_b = open_cache(root.path().join("rust-cache-b")).await;

        let digest = "a".repeat(crunch_rust_cache_core::BLAKE3_HEX_CHARS);
        let action = canonical_rust_action(RustUnitActionInput {
            unit_id: "p2p-unit".to_string(),
            package_id: "p2p-pkg".to_string(),
            crate_name: "p2p_crate".to_string(),
            target_kind: "lib".to_string(),
            execution_kind: "target".to_string(),
            host_triple: "x86_64-unknown-linux-gnu".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            profile: "release".to_string(),
            mode: "build".to_string(),
            features: Vec::new(),
            source_digest_blake3: digest.clone(),
            compiler_digest_blake3: digest.clone(),
            compiler_version_digest_blake3: digest.clone(),
            toolchain_closure_digest_blake3: digest.clone(),
            execution_platform_digest_blake3: digest.clone(),
            semantic_arguments: vec![RustSemanticArgument {
                value: "--crate-type=lib".to_string(),
                contains_absolute_path: false,
                absolute_paths_classified: false,
            }],
            admitted_environment: BTreeMap::new(),
            dependency_artifacts: Vec::new(),
            host_artifacts: Vec::new(),
            build_script_facts: vec![RustBuildFact {
                name: "none".to_string(),
                value_digest_blake3: digest.clone(),
            }],
            native_link_facts: Vec::new(),
            compiler_policy_digest_blake3: digest,
        })
        .unwrap();

        let local_policy = LocalCachePolicy {
            reads_enabled: true,
            writes_enabled: true,
            ..LocalCachePolicy::default()
        };
        let shared_policy = SharedRustCachePolicy {
            reads_enabled: true,
            publishes_enabled: true,
            ..SharedRustCachePolicy::default()
        };
        let trust_policy = RustResultTrustPolicy {
            schema: SHARED_RUST_TRUST_POLICY_SCHEMA.to_string(),
            policy_id: "aspen-fleet-trust-v1".to_string(),
            accepted_producer_policy_ids: vec!["aspen-rust-cache-v1".to_string()],
            trusted_keys: vec![TrustedRustResultKey {
                signer_name: "aspen1".to_string(),
                verifier_key_hex: data_encoding::HEXLOWER.encode(key_a.verifying_key().as_bytes()),
            }],
        };

        let producer_out = root.path().join("producer-out");
        fs::create_dir_all(&producer_out).unwrap();
        let artifact_payload = b"compiled-rlib-bytes-from-aspen1-p2p-mesh";
        fs::write(producer_out.join("libp2p_crate.rlib"), artifact_payload).unwrap();
        let receipt_ref = format!("mantle-rust-receipt://blake3/{}", "d".repeat(64));
        let unit_result = cache_a
            .publish(PublishRequest {
                action: &action,
                output_dir: &producer_out,
                producer_receipt_ref: &receipt_ref,
                policy: &local_policy,
            })
            .await
            .expect("local publish on host a");

        // 4. Host A publishes via HttpRustResultSource (PUT with If-None-Match: *) to Host A's cas-serve.
        let url_a = format!("http://{}", handle_a_http.local_addr());
        let source_a = HttpRustResultSource::new(&url_a, Duration::from_secs(10)).expect("source a");
        let publish_report = cache_a
            .publish_shared(&source_a, SharedPublishRequest {
                result: &unit_result,
                producer: RustResultProducerIdentity {
                    producer_id: "mantle-rust-cache-daemon".to_string(),
                    producer_policy_id: "aspen-rust-cache-v1".to_string(),
                },
                signer_name: "aspen1".to_string(),
                signing_key: &key_a,
                policy: &shared_policy,
            })
            .await
            .expect("publish shared rust result to host a cas-serve");
        assert_eq!(publish_report.publication_order, vec!["object", "envelope", "candidate"]);

        // Re-publishing identical immutable artifacts exercises 412 Precondition Failed + GET verification!
        cache_a
            .publish_shared(&source_a, SharedPublishRequest {
                result: &unit_result,
                producer: RustResultProducerIdentity {
                    producer_id: "mantle-rust-cache-daemon".to_string(),
                    producer_policy_id: "aspen-rust-cache-v1".to_string(),
                },
                signer_name: "aspen1".to_string(),
                signing_key: &key_a,
                policy: &shared_policy,
            })
            .await
            .expect("idempotent re-publish with If-None-Match: * must succeed");

        // 5. Host B queries its OWN loopback cas-serve -> misses locally -> reads through over
        //    Ed25519-pinned Iroh QUIC from Host A -> verifies Ed25519 signature & BLAKE3 -> HIT!
        let url_b = format!("http://{}", handle_b_http.local_addr());
        let source_b: Arc<dyn RustResultSource> =
            Arc::new(HttpRustResultSource::new(&url_b, Duration::from_secs(10)).expect("source b"));
        let consumer_out = root.path().join("consumer-out");
        let restore_report = cache_b
            .restore_shared(SharedRestoreRequest {
                action: &action,
                output_dir: &consumer_out,
                local_policy: &local_policy,
                shared_policy: &shared_policy,
                trust_policy: &trust_policy,
                sources: &[Arc::clone(&source_b)],
            })
            .await
            .expect("host b restore_shared over iroh quic");

        assert_eq!(restore_report.disposition, SHARED_CACHE_HIT, "report: {restore_report:?}");
        assert!(!restore_report.compiler_executed);
        assert!(restore_report.transferred_bytes > 0);
        assert_eq!(fs::read(consumer_out.join("libp2p_crate.rlib")).unwrap(), artifact_payload);
        assert!(handle_b_http.metrics().snapshot().peer_hits >= 1);

        // 6. Shut down Host A completely; Host B must still serve the locally cached shared result to a
        //    fresh consumer!
        server_a_iroh.shutdown();
        handle_a_http.shutdown();

        let cache_b2 = open_cache(root.path().join("rust-cache-b2")).await;
        let consumer_out_2 = root.path().join("consumer-out-2");
        let cached_report = cache_b2
            .restore_shared(SharedRestoreRequest {
                action: &action,
                output_dir: &consumer_out_2,
                local_policy: &local_policy,
                shared_policy: &shared_policy,
                trust_policy: &trust_policy,
                sources: &[source_b],
            })
            .await
            .expect("host b local cache hit after host a shutdown");
        assert_eq!(cached_report.disposition, SHARED_CACHE_HIT);
        assert_eq!(fs::read(consumer_out_2.join("libp2p_crate.rlib")).unwrap(), artifact_payload);

        iroh_b.shutdown();
        handle_b_http.shutdown();

        // 7. Pin exact source_id formula for http://127.0.0.1:7780 (used in mantle-rust-cache-policy.json).
        let canonical_7780 = HttpRustResultSource::new("http://127.0.0.1:7780", Duration::from_secs(5)).unwrap();
        assert_eq!(
            canonical_7780.source_id(),
            "mantle-rust-source://blake3/3bb60c72c5c1a3ea54864cb56a7952f827fd309794b901886cc2d1dad9343e92"
        );
    }

    #[test]
    fn cas_server_enforces_envelope_schema_noclobber_put_bearer_auth_and_concurrent_workers() {
        let root = TempDir::new().expect("tempdir");

        // 1. Envelope PUT rejects arbitrary/non-envelope JSON and mismatched envelope_id.
        let store = CasDirectoryStore::open(root.path().join("store-unit")).expect("open store");
        let fake_id = CasObjectId::parse(&"1".repeat(64)).expect("id");
        let env_route = SharedRustCasRoute::Envelope {
            envelope_id: fake_id.clone(),
        };
        let err = store.put_shared_rust(&env_route, br#"{"arbitrary":true}"#, false).unwrap_err();
        assert!(matches!(err, CasServerError::Protocol(CasHttpError::MalformedRequest(_))));

        // 2. Unconditional noclobber: omitting If-None-Match still refuses overwriting existing object.
        let payload = b"immutable-shared-object";
        let obj_id = CasObjectId::from_bytes(payload);
        let obj_route = SharedRustCasRoute::Object { object_id: obj_id };
        store.put_shared_rust(&obj_route, payload, false).expect("first put");
        let clobber = store.put_shared_rust(&obj_route, payload, false).unwrap_err();
        assert!(matches!(clobber, CasServerError::Protocol(CasHttpError::PreconditionFailed(_))));

        // 3. Non-loopback PUT refused when no bearer token is configured.
        let tailscale_addr = SocketAddrV4::new(std::net::Ipv4Addr::new(100, 64, 0, 10), 7780);
        let sample_path = "/v1/cas/objects/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(
            authorize_put_request(&[], sample_path, tailscale_addr, false, PutAuthConfig::default(), 1_700_000_000),
            Err((403, "Forbidden", "non-loopback-put-requires-bearer-auth"))
        );
        assert_eq!(
            authorize_put_request(
                &["Authorization: Bearer secret-cas-tok"],
                sample_path,
                tailscale_addr,
                false,
                PutAuthConfig {
                    put_bearer_token: Some("secret-cas-tok"),
                    ucan_verifying_key: None,
                },
                1_700_000_000,
            ),
            Ok(())
        );
        assert_eq!(
            authorize_put_request(
                &["Authorization: Bearer wrong"],
                sample_path,
                tailscale_addr,
                false,
                PutAuthConfig {
                    put_bearer_token: Some("secret-cas-tok"),
                    ucan_verifying_key: None,
                },
                1_700_000_000,
            ),
            Err((401, "Unauthorized", "invalid-bearer-token"))
        );

        // 4. Live HTTP server enforces bearer auth on PUT AND serves health concurrently while another
        //    socket is stalled (proving worker pool does not block accept thread!).
        let handle = CasHttpServer::bind(SocketAddr::from_str("127.0.0.1:0").unwrap(), root.path().join("store-live"))
            .expect("bind cas")
            .with_put_bearer_token("cas-live-secret")
            .spawn()
            .expect("spawn cas");
        let addr = SocketAddr::V4(handle.local_addr());

        // Hold one stalled connection open without sending HTTP headers.
        let _stalled = TcpStream::connect(addr).expect("connect stalled socket");

        // Another connection immediately succeeds on GET /v1/cas/health!
        let client = CasHttpClient::default();
        client.health(addr).expect("concurrent health check must not be blocked by stalled socket");

        // Unauthenticated PUT fails with 401.
        let put_payload = b"hello-auth-cas";
        let put_id = CasObjectId::from_bytes(put_payload);
        let unauth_err = client.put_object(addr, &put_id, put_payload).unwrap_err();
        assert!(matches!(unauth_err, CasServerError::RemoteStatus { status: 401, .. }));

        // Authenticated PUT with Bearer token succeeds with 200.
        let mut raw = TcpStream::connect(addr).expect("connect auth put");
        let req = format!(
            "PUT /v1/cas/objects/{put_id} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer cas-live-secret\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            put_payload.len()
        );
        raw.write_all(req.as_bytes()).unwrap();
        raw.write_all(put_payload).unwrap();
        raw.flush().unwrap();
        let (status, _) = read_http_response(&mut raw, Duration::from_secs(5)).expect("read auth put response");
        assert_eq!(status, 200);

        drop(_stalled);
        handle.shutdown();
    }

    #[test]
    fn slowloris_byte_trickle_cut_off_at_cumulative_deadline() {
        // 1. Slow-drip header bytes (1 byte every 35ms) must be cut off at a 200ms cumulative deadline
        //    instead of resetting SO_RCVTIMEO on every byte!
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let dripper = thread::spawn(move || {
            let mut client = TcpStream::connect(addr).expect("connect dripper");
            let slow_headers = b"GET /v1/cas/health HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Slow: ";
            for &b in slow_headers {
                if client.write_all(&[b]).is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(35));
            }
            for _ in 0..40 {
                if client.write_all(b"a").is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(35));
            }
        });
        let (mut server_stream, _) = listener.accept().expect("accept dripper");
        let started = Instant::now();
        let head_err = read_http_head(&mut server_stream, Instant::now() + Duration::from_millis(200))
            .expect_err("slow-drip headers must time out at cumulative deadline");
        let elapsed = started.elapsed();
        assert!(
            matches!(head_err, CasServerError::Io { ref source, .. } if matches!(source.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)),
            "expected timeout error on slow-drip headers, got: {head_err:?}"
        );
        assert!(elapsed < Duration::from_millis(900), "head timeout took too long: {elapsed:?}");
        drop(server_stream);
        let _ = dripper.join();

        // 2. Slow-drip body bytes (1 byte every 35ms) must also be cut off at cumulative deadline!
        let listener2 = TcpListener::bind("127.0.0.1:0").expect("bind listener2");
        let addr2 = listener2.local_addr().expect("local addr2");
        let body_dripper = thread::spawn(move || {
            let mut client = TcpStream::connect(addr2).expect("connect body dripper");
            for _ in 0..40 {
                if client.write_all(b"x").is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(35));
            }
        });
        let (mut server_stream2, _) = listener2.accept().expect("accept body dripper");
        let started2 = Instant::now();
        let body_err =
            read_exact_body(&mut server_stream2, Vec::new(), 40, Instant::now() + Duration::from_millis(200))
                .expect_err("slow-drip body must time out at cumulative deadline");
        let elapsed2 = started2.elapsed();
        assert!(
            matches!(body_err, CasServerError::Io { ref source, .. } if matches!(source.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)),
            "expected timeout error on slow-drip body, got: {body_err:?}"
        );
        assert!(elapsed2 < Duration::from_millis(900), "body timeout took too long: {elapsed2:?}");
        drop(server_stream2);
        let _ = body_dripper.join();
    }

    #[test]
    fn cas_server_ucan_enforces_ed25519_capability_expiry_and_resource_attenuation() {
        use crunch_rust_cache_core::ucan::UCAN_SCHEMA_V1;
        use crunch_rust_cache_core::ucan::UcanCapability;
        use crunch_rust_cache_core::ucan::UcanPayload;
        use crunch_rust_cache_core::ucan::encode_ed25519_key_hex;
        use crunch_rust_cache_core::ucan::mint_ucan_token;
        use ed25519_dalek::SigningKey;

        let root = TempDir::new().expect("tempdir");
        let seed = [42_u8; 32];
        let wrong_seed = [99_u8; 32];
        let verifying_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        let wrong_verifying_key = SigningKey::from_bytes(&wrong_seed).verifying_key().to_bytes();
        let vk_hex = encode_ed25519_key_hex(&verifying_key);
        let wrong_vk_hex = encode_ed25519_key_hex(&wrong_verifying_key);
        let now = current_unix_secs();

        // Reject invalid verifying key hex fail-closed on server construction.
        let bad_server =
            CasHttpServer::bind(SocketAddr::from_str("127.0.0.1:0").unwrap(), root.path().join("store-bad"))
                .expect("bind bad")
                .with_ucan_verifying_key("not-a-valid-key");
        assert!(bad_server.is_err());

        // Spawn loopback server requiring Ed25519 UCAN verification (and preserving bearer compat).
        let handle = CasHttpServer::bind(SocketAddr::from_str("127.0.0.1:0").unwrap(), root.path().join("store-ucan"))
            .expect("bind cas ucan")
            .with_ucan_verifying_key(&vk_hex)
            .expect("configure ucan key")
            .spawn()
            .expect("spawn cas ucan");
        let addr = SocketAddr::V4(handle.local_addr());

        let send_put_with_auth = |path: &str, body: &[u8], auth_header: Option<&str>| -> (u16, Vec<u8>) {
            let mut stream = TcpStream::connect(addr).expect("connect ucan put");
            let auth_line = auth_header.map_or_else(String::new, |h| format!("Authorization: {h}\r\n"));
            let req = format!(
                "PUT {path} HTTP/1.1\r\nHost: {addr}\r\n{auth_line}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(req.as_bytes()).expect("write head");
            stream.write_all(body).expect("write body");
            stream.flush().expect("flush");
            read_http_response(&mut stream, Duration::from_secs(5)).expect("read response")
        };

        let obj_bytes = b"capability-addressed-cas-object-v1";
        let obj_id = CasObjectId::from_bytes(obj_bytes);
        let obj_path = obj_id.object_path();

        // 1. Missing Authorization fails closed with 401.
        let (status, _) = send_put_with_auth(&obj_path, obj_bytes, None);
        assert_eq!(status, 401);

        // 2. Valid cas:put UCAN scoped to /v1/cas/ succeeds (200) and stores object.
        let valid_token = mint_ucan_token(&seed, &UcanPayload {
            schema: UCAN_SCHEMA_V1.to_string(),
            issuer_key_hex: vk_hex.clone(),
            audience: "aspen2".to_string(),
            capabilities: vec![UcanCapability::CasPut],
            resource_prefix: "/v1/cas/".to_string(),
            issued_at_secs: now.saturating_sub(30),
            expires_at_secs: now.saturating_add(300),
            nonce_hex: "0123456789abcdef0123456789abcdef".to_string(),
        })
        .expect("mint valid token");

        let client = CasHttpClient::default().with_ucan_token(&valid_token);
        client.put_object(addr, &obj_id, obj_bytes).expect("valid UCAN PUT must succeed");
        let fetched = client.get_object(addr, &obj_id).expect("get stored object").expect("object present");
        assert_eq!(fetched, obj_bytes);

        // 3. Expired UCAN token is rejected fail-closed (401).
        let expired_token = mint_ucan_token(&seed, &UcanPayload {
            schema: UCAN_SCHEMA_V1.to_string(),
            issuer_key_hex: vk_hex.clone(),
            audience: "aspen2".to_string(),
            capabilities: vec![UcanCapability::CasPut],
            resource_prefix: "/v1/cas/".to_string(),
            issued_at_secs: now.saturating_sub(600),
            expires_at_secs: now.saturating_sub(1),
            nonce_hex: "1123456789abcdef0123456789abcdef".to_string(),
        })
        .expect("mint expired token");
        let (status, _) = send_put_with_auth(&obj_path, obj_bytes, Some(&format!("Ucan {expired_token}")));
        assert_eq!(status, 401);

        // 4. Token signed by wrong key / tampered signature is rejected fail-closed (401).
        let wrong_key_token = mint_ucan_token(&wrong_seed, &UcanPayload {
            schema: UCAN_SCHEMA_V1.to_string(),
            issuer_key_hex: wrong_vk_hex,
            audience: "aspen2".to_string(),
            capabilities: vec![UcanCapability::CasPut],
            resource_prefix: "/v1/cas/".to_string(),
            issued_at_secs: now.saturating_sub(30),
            expires_at_secs: now.saturating_add(300),
            nonce_hex: "2123456789abcdef0123456789abcdef".to_string(),
        })
        .expect("mint wrong-key token");
        let (status, _) = send_put_with_auth(&obj_path, obj_bytes, Some(&format!("Ucan {wrong_key_token}")));
        assert_eq!(status, 401);

        let (p, s) = valid_token.split_once('.').expect("token segments");
        let tampered_sig = format!("{p}.{}{}", if s.starts_with('a') { 'b' } else { 'a' }, &s[1..]);
        let (status, _) = send_put_with_auth(&obj_path, obj_bytes, Some(&format!("Ucan {tampered_sig}")));
        assert_eq!(status, 401);

        // 5. Token missing cas:put capability (only receipt:append) is rejected fail-closed (403).
        let wrong_cap_token = mint_ucan_token(&seed, &UcanPayload {
            schema: UCAN_SCHEMA_V1.to_string(),
            issuer_key_hex: vk_hex.clone(),
            audience: "aspen2".to_string(),
            capabilities: vec![UcanCapability::ReceiptAppend],
            resource_prefix: "/v1/cas/".to_string(),
            issued_at_secs: now.saturating_sub(30),
            expires_at_secs: now.saturating_add(300),
            nonce_hex: "3123456789abcdef0123456789abcdef".to_string(),
        })
        .expect("mint wrong-cap token");
        let (status, _) = send_put_with_auth(&obj_path, obj_bytes, Some(&format!("Ucan {wrong_cap_token}")));
        assert_eq!(status, 403);

        // 6. Narrowed resource /v1/cas/eval-cache/ is REJECTED on /v1/cas/objects/ (403) but ADMITTED on
        //    /v1/cas/eval-cache/<b3>.json (200).
        let eval_only_token = mint_ucan_token(&seed, &UcanPayload {
            schema: UCAN_SCHEMA_V1.to_string(),
            issuer_key_hex: vk_hex,
            audience: "aspen2".to_string(),
            capabilities: vec![UcanCapability::CasPut],
            resource_prefix: "/v1/cas/eval-cache/".to_string(),
            issued_at_secs: now.saturating_sub(30),
            expires_at_secs: now.saturating_add(300),
            nonce_hex: "4123456789abcdef0123456789abcdef".to_string(),
        })
        .expect("mint narrowed eval-cache token");
        let (status, _) = send_put_with_auth(&obj_path, obj_bytes, Some(&format!("Ucan {eval_only_token}")));
        assert_eq!(status, 403);

        let eval_key = "b".repeat(64);
        let eval_path = format!("/v1/cas/eval-cache/{eval_key}.json");
        let (status, _) =
            send_put_with_auth(&eval_path, br#"{"cached":true}"#, Some(&format!("Ucan {eval_only_token}")));
        assert_eq!(status, 200);

        handle.shutdown();
    }

    #[test]
    fn ucan_env_and_file_loaders_enforce_fail_closed_invariants() {
        use crunch_rust_cache_core::ucan::UCAN_SCHEMA_V1;
        use crunch_rust_cache_core::ucan::UcanCapability;
        use crunch_rust_cache_core::ucan::UcanPayload;
        use crunch_rust_cache_core::ucan::encode_ed25519_key_hex;
        use crunch_rust_cache_core::ucan::mint_ucan_token;
        use ed25519_dalek::SigningKey;

        let _write_guard = CAS_UCAN_ENV_LOCK.write().unwrap_or_else(|e| e.into_inner());
        OWNS_CAS_UCAN_ENV_WRITE_LOCK.with(|flag| flag.set(true));

        struct EnvRestore {
            saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
        }
        impl EnvRestore {
            fn capture(keys: &[&'static str]) -> Self {
                let saved = keys.iter().map(|&k| (k, std::env::var_os(k))).collect();
                for &k in keys {
                    // SAFETY: Serialized under CAS_UCAN_ENV_LOCK write guard inside unit test.
                    unsafe {
                        std::env::remove_var(k);
                    }
                }
                Self { saved }
            }
            fn set(&self, key: &'static str, val: &str) {
                // SAFETY: Serialized under CAS_UCAN_ENV_LOCK write guard inside unit test.
                unsafe {
                    std::env::set_var(key, val);
                }
            }
            fn remove(&self, key: &'static str) {
                // SAFETY: Serialized under CAS_UCAN_ENV_LOCK write guard inside unit test.
                unsafe {
                    std::env::remove_var(key);
                }
            }
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                for (key, prev) in &self.saved {
                    // SAFETY: Serialized under CAS_UCAN_ENV_LOCK write guard inside unit test.
                    unsafe {
                        match prev {
                            Some(val) => std::env::set_var(key, val),
                            None => std::env::remove_var(key),
                        }
                    }
                }
                OWNS_CAS_UCAN_ENV_WRITE_LOCK.with(|flag| flag.set(false));
            }
        }

        let env = EnvRestore::capture(&[
            MANTLE_CAS_UCAN_VERIFYING_KEY_ENV,
            MANTLE_CAS_UCAN_VERIFYING_KEY_FILE_ENV,
            MANTLE_CAS_UCAN_TOKEN_ENV,
            MANTLE_CAS_UCAN_TOKEN_FILE_ENV,
            SYSTEMD_CREDENTIALS_DIRECTORY_ENV,
        ]);

        let root = TempDir::new().expect("tempdir");
        let seed = [77_u8; 32];
        let vk_bytes = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        let vk_hex = encode_ed25519_key_hex(&vk_bytes);

        // 1. Unset env returns None for token.
        assert_eq!(load_ucan_token_from_env().expect("unset token"), None);

        // 2. Embedded CR/LF in MANTLE_CAS_UCAN_TOKEN and CR/LF/NUL in MANTLE_CAS_UCAN_TOKEN_FILE rejected
        //    fail-closed.
        for bad in ["tok\r\nX-Inject: 1", "tok\nnext", "tok\rnext"] {
            env.set(MANTLE_CAS_UCAN_TOKEN_ENV, bad);
            assert!(load_ucan_token_from_env().is_err(), "must reject control byte in env {bad:?}");
        }
        env.remove(MANTLE_CAS_UCAN_TOKEN_ENV);

        let nul_tok_file = root.path().join("nul.ucan");
        fs::write(&nul_tok_file, b"tok\0nul\n").expect("write nul token file");
        env.set(MANTLE_CAS_UCAN_TOKEN_FILE_ENV, nul_tok_file.to_str().unwrap());
        assert!(load_ucan_token_from_env().is_err(), "must reject NUL byte in token file");
        assert!(validate_ucan_header_token("tok\0nul", "ucan-token").is_err());

        let crlf_tok_file = root.path().join("crlf.ucan");
        fs::write(&crlf_tok_file, b"tok\r\nX-Inject: 1\n").expect("write crlf token file");
        env.set(MANTLE_CAS_UCAN_TOKEN_FILE_ENV, crlf_tok_file.to_str().unwrap());
        assert!(load_ucan_token_from_env().is_err(), "must reject embedded CRLF in token file");

        // 3. Missing or empty MANTLE_CAS_UCAN_TOKEN_FILE rejected fail-closed.
        let missing_tok = root.path().join("does-not-exist.ucan");
        env.set(MANTLE_CAS_UCAN_TOKEN_FILE_ENV, missing_tok.to_str().unwrap());
        assert!(load_ucan_token_from_env().is_err());

        let empty_tok = root.path().join("empty.ucan");
        fs::write(&empty_tok, "   \n").expect("write empty token file");
        env.set(MANTLE_CAS_UCAN_TOKEN_FILE_ENV, empty_tok.to_str().unwrap());
        assert!(load_ucan_token_from_env().is_err());

        // 4. Missing or invalid MANTLE_CAS_UCAN_VERIFYING_KEY_FILE rejected fail-closed.
        let missing_vk = root.path().join("missing-vk.pub");
        env.set(MANTLE_CAS_UCAN_VERIFYING_KEY_FILE_ENV, missing_vk.to_str().unwrap());
        let missing_vk_res =
            CasHttpServer::bind(SocketAddr::from_str("127.0.0.1:0").unwrap(), root.path().join("store-missing-vk"))
                .expect("bind")
                .with_ucan_verifying_key_from_env();
        assert!(missing_vk_res.is_err());

        let bad_vk_file = root.path().join("bad-vk.pub");
        fs::write(&bad_vk_file, "not-64-hex\n").expect("write bad vk");
        env.set(MANTLE_CAS_UCAN_VERIFYING_KEY_FILE_ENV, bad_vk_file.to_str().unwrap());
        let bad_vk_res =
            CasHttpServer::bind(SocketAddr::from_str("127.0.0.1:0").unwrap(), root.path().join("store-bad-vk"))
                .expect("bind")
                .with_ucan_verifying_key_from_env();
        assert!(bad_vk_res.is_err());

        // 5. Valid MANTLE_CAS_UCAN_VERIFYING_KEY_FILE + MANTLE_CAS_UCAN_TOKEN_FILE end-to-end with
        //    CasHttpClient::default().
        let vk_file = root.path().join("ucan-verifying.pub");
        fs::write(&vk_file, format!("  {vk_hex}\n")).expect("write vk file");
        env.set(MANTLE_CAS_UCAN_VERIFYING_KEY_FILE_ENV, vk_file.to_str().unwrap());

        let handle =
            CasHttpServer::bind(SocketAddr::from_str("127.0.0.1:0").unwrap(), root.path().join("store-file-env"))
                .expect("bind")
                .with_ucan_verifying_key_from_env()
                .expect("load vk from file env")
                .spawn()
                .expect("spawn");
        let addr = SocketAddr::V4(handle.local_addr());

        // Unauthenticated client fails with 401.
        env.remove(MANTLE_CAS_UCAN_TOKEN_FILE_ENV);
        let obj = b"ucan-file-env-payload";
        let obj_id = CasObjectId::from_bytes(obj);
        let err = CasHttpClient::default().put_object(addr, &obj_id, obj).unwrap_err();
        assert!(matches!(err, CasServerError::RemoteStatus { status: 401, .. }));

        // Mint valid token, write to file with trailing newline, set MANTLE_CAS_UCAN_TOKEN_FILE.
        let now = current_unix_secs();
        let token = mint_ucan_token(&seed, &UcanPayload {
            schema: UCAN_SCHEMA_V1.to_string(),
            issuer_key_hex: vk_hex,
            audience: "aspen2".to_string(),
            capabilities: vec![UcanCapability::CasPut],
            resource_prefix: "/v1/cas/".to_string(),
            issued_at_secs: now.saturating_sub(30),
            expires_at_secs: now.saturating_add(300),
            nonce_hex: "5123456789abcdef0123456789abcdef".to_string(),
        })
        .expect("mint");
        let tok_file = root.path().join("token.ucan");
        fs::write(&tok_file, format!("{token}\n")).expect("write token file");
        env.set(MANTLE_CAS_UCAN_TOKEN_FILE_ENV, tok_file.to_str().unwrap());

        assert_eq!(load_ucan_token_from_env().expect("load token file").as_deref(), Some(token.as_str()));
        CasHttpClient::default()
            .put_object(addr, &obj_id, obj)
            .expect("CasHttpClient::default() must auto-load MANTLE_CAS_UCAN_TOKEN_FILE");

        // 6. Unset MANTLE_CAS_UCAN_TOKEN_FILE and deliver via systemd CREDENTIALS_DIRECTORY/cas-put.ucan.
        env.remove(MANTLE_CAS_UCAN_TOKEN_FILE_ENV);
        let creds_dir = root.path().join("systemd-creds");
        fs::create_dir(&creds_dir).expect("create creds dir");
        fs::write(creds_dir.join(SYSTEMD_CAS_PUT_UCAN_CREDENTIAL_NAME), format!("{token}\n"))
            .expect("write systemd credential");
        env.set(SYSTEMD_CREDENTIALS_DIRECTORY_ENV, creds_dir.to_str().unwrap());

        assert_eq!(load_ucan_token_from_env().expect("load systemd credential").as_deref(), Some(token.as_str()));
        let cred_obj = b"ucan-systemd-credential-payload";
        let cred_obj_id = CasObjectId::from_bytes(cred_obj);
        CasHttpClient::default()
            .put_object(addr, &cred_obj_id, cred_obj)
            .expect("CasHttpClient::default() must auto-load CREDENTIALS_DIRECTORY/cas-put.ucan");

        handle.shutdown();
    }

    #[test]
    fn ucan_token_loads_from_systemd_credentials_directory_and_fails_closed() {
        let root = TempDir::new().expect("tempdir");
        let empty_creds_dir = root.path().join("empty-creds");
        fs::create_dir(&empty_creds_dir).expect("create empty creds dir");
        let valid_creds_dir = root.path().join("valid-creds");
        fs::create_dir(&valid_creds_dir).expect("create valid creds dir");
        fs::write(valid_creds_dir.join(SYSTEMD_CAS_PUT_UCAN_CREDENTIAL_NAME), "  cred-tok-v1\n")
            .expect("write valid credential");

        let lookup = |token: Option<&str>, file: Option<&str>, creds: Option<&str>| {
            let token = token.map(str::to_string);
            let file = file.map(str::to_string);
            let creds = creds.map(str::to_string);
            load_ucan_token_from_env_with(move |key| {
                let value = match key {
                    MANTLE_CAS_UCAN_TOKEN_ENV => token.clone(),
                    MANTLE_CAS_UCAN_TOKEN_FILE_ENV => file.clone(),
                    SYSTEMD_CREDENTIALS_DIRECTORY_ENV => creds.clone(),
                    _ => None,
                };
                value.ok_or(std::env::VarError::NotPresent)
            })
        };

        // 1. Loads from CREDENTIALS_DIRECTORY/cas-put.ucan when env vars are unset.
        let valid_creds_str = valid_creds_dir.to_str().unwrap();
        assert_eq!(lookup(None, None, Some(valid_creds_str)).expect("load cred").as_deref(), Some("cred-tok-v1"));

        // 1b. Explicitly set whitespace-only or empty MANTLE_CAS_UCAN_TOKEN_FILE / MANTLE_CAS_UCAN_TOKEN
        //     must fail closed and NEVER silently fall through to CREDENTIALS_DIRECTORY.
        for blank in ["", "   ", "\t\n "] {
            assert!(
                lookup(None, Some(blank), Some(valid_creds_str)).is_err(),
                "whitespace-only MANTLE_CAS_UCAN_TOKEN_FILE={blank:?} must fail closed instead of falling back to CREDENTIALS_DIRECTORY"
            );
            assert!(
                lookup(Some(blank), None, Some(valid_creds_str)).is_err(),
                "whitespace-only MANTLE_CAS_UCAN_TOKEN={blank:?} must fail closed instead of falling back to CREDENTIALS_DIRECTORY"
            );
        }
        assert!(
            lookup(Some("   "), Some("  "), Some(valid_creds_str)).is_err(),
            "blank env vars must fail closed instead of falling back to CREDENTIALS_DIRECTORY"
        );

        // 2. Explicit env vars retain precedence over CREDENTIALS_DIRECTORY.
        let file_tok_path = root.path().join("file.ucan");
        fs::write(&file_tok_path, "file-tok-v1\n").expect("write file token");
        assert_eq!(
            lookup(Some("env-tok-v1"), Some(file_tok_path.to_str().unwrap()), Some(valid_creds_str))
                .expect("env precedence")
                .as_deref(),
            Some("env-tok-v1")
        );
        assert_eq!(
            lookup(None, Some(file_tok_path.to_str().unwrap()), Some(valid_creds_str))
                .expect("file precedence")
                .as_deref(),
            Some("file-tok-v1")
        );

        // 3. Missing cas-put.ucan inside valid CREDENTIALS_DIRECTORY or blank CREDENTIALS_DIRECTORY returns
        //    Ok(None).
        assert_eq!(lookup(None, None, Some(empty_creds_dir.to_str().unwrap())).expect("missing cred file"), None);
        assert_eq!(lookup(None, None, Some("   ")).expect("blank cred dir"), None);
        assert_eq!(lookup(None, None, None).expect("unset cred dir"), None);

        // 4. Empty or corrupt cas-put.ucan fails closed.
        for (name, payload) in [
            ("empty", &b"   \n"[..]),
            ("crlf", &b"tok\r\nX-Inject: 1\n"[..]),
            ("lf", &b"tok\nnext"[..]),
            ("nul", &b"tok\0nul\n"[..]),
        ] {
            let bad_dir = root.path().join(format!("bad-{name}"));
            fs::create_dir(&bad_dir).expect("create bad dir");
            fs::write(bad_dir.join(SYSTEMD_CAS_PUT_UCAN_CREDENTIAL_NAME), payload).expect("write bad cred");
            assert!(
                lookup(None, None, Some(bad_dir.to_str().unwrap())).is_err(),
                "must fail closed on {name} credential payload"
            );
        }

        // 5. Non-regular cas-put.ucan (directory) fails closed.
        let dir_cred = root.path().join("dir-cred");
        fs::create_dir_all(dir_cred.join(SYSTEMD_CAS_PUT_UCAN_CREDENTIAL_NAME)).expect("create dir cred");
        assert!(lookup(None, None, Some(dir_cred.to_str().unwrap())).is_err(), "must reject directory credential");

        // 6. Relative, traversal, or control-byte CREDENTIALS_DIRECTORY fails closed.
        for bad_dir in [
            "relative/creds",
            "/run/credentials/../etc",
            "/run/creds\nfoo",
            "/run/creds\0foo",
        ] {
            assert!(lookup(None, None, Some(bad_dir)).is_err(), "must reject unsafe CREDENTIALS_DIRECTORY {bad_dir:?}");
        }
    }

    #[test]
    fn rustc_cache_put_keyed_is_write_once_and_rejects_conflict_with_409() {
        use crunch_rust_cache_core::cas_http::CasKeyedNamespace;

        let store_dir = TempDir::new().expect("create temp store dir");
        let bind_addr = SocketAddr::from_str("127.0.0.1:0").expect("parse loopback");
        let server = CasHttpServer::bind(bind_addr, store_dir.path().to_path_buf()).expect("bind cas server");
        let addr = server.local_addr();
        let handle = server.spawn().expect("spawn cas server");

        let send_put = |path: &str, body: &[u8]| -> (u16, Vec<u8>) {
            let mut stream = TcpStream::connect(SocketAddr::V4(addr)).expect("connect cas server");
            let req = format!(
                "PUT {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(req.as_bytes()).expect("write put head");
            stream.write_all(body).expect("write put body");
            stream.flush().expect("flush put");
            read_http_response(&mut stream, Duration::from_secs(5)).expect("read put response")
        };

        let send_get = |path: &str| -> (u16, Vec<u8>) {
            let mut stream = TcpStream::connect(SocketAddr::V4(addr)).expect("connect cas server");
            let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            stream.write_all(req.as_bytes()).expect("write get head");
            stream.flush().expect("flush get");
            read_http_response(&mut stream, Duration::from_secs(5)).expect("read get response")
        };

        let key = CasObjectId::from_bytes(b"rustc-cache-write-once-key").as_str().to_string();
        let rustc_path = CasKeyedNamespace::RustcCache.canonical_path(&key);
        let original = br#"{"schema":"mantle.gocache.v1","output":"authentic"}"#;
        let poisoned = br#"{"schema":"mantle.gocache.v1","output":"POISONED"}"#;

        // 1. Initial PUT succeeds (200 OK).
        let (status, _) = send_put(&rustc_path, original);
        assert_eq!(status, 200);

        // 2. Identical re-PUT succeeds idempotently (200 OK).
        let (status, _) = send_put(&rustc_path, original);
        assert_eq!(status, 200);

        // 3. Conflicting overwrite MUST fail closed with 409 Conflict and preserve original bytes!
        let (status, err_body) = send_put(&rustc_path, poisoned);
        assert_eq!(status, 409, "conflicting RustcCache overwrite must return 409 Conflict");
        let parsed: ErrorBody = serde_json::from_slice(&err_body).expect("valid conflict error json");
        assert_eq!(parsed.error, "conflict");

        let (get_status, fetched) = send_get(&rustc_path);
        assert_eq!(get_status, 200);
        assert_eq!(fetched.as_slice(), original);

        // 4. Direct store check: conflicting put_keyed on RustcCache returns RemoteStatus 409, while
        //    EvalCache remains overwriteable.
        let store = CasDirectoryStore::open(store_dir.path().to_path_buf()).expect("reopen store");
        assert!(store.put_keyed(CasKeyedNamespace::RustcCache, &key, original).is_ok());
        let conflict = store
            .put_keyed(CasKeyedNamespace::RustcCache, &key, poisoned)
            .expect_err("direct conflicting RustcCache put_keyed must fail");
        assert!(matches!(conflict, CasServerError::RemoteStatus { status: 409, .. }));

        let eval_v1 = br#"{"eval":"v1"}"#;
        let eval_v2 = br#"{"eval":"v2"}"#;
        store.put_keyed(CasKeyedNamespace::EvalCache, &key, eval_v1).expect("eval v1");
        store.put_keyed(CasKeyedNamespace::EvalCache, &key, eval_v2).expect("eval v2 overwrite");
        assert_eq!(
            store.get_keyed(CasKeyedNamespace::EvalCache, &key).expect("get eval").as_deref(),
            Some(&eval_v2[..])
        );

        handle.shutdown();
    }
}
