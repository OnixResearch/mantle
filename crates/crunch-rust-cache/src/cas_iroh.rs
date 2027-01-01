//! Real QUIC (TLS 1.3 + Ed25519 peer-authenticated) transport for Mantle CAS
//! over the `/onix/mantle-cas/1` ALPN.
//!
//! Uses `quinn` + `rustls` (`ring` crypto provider) already present in the
//! workspace lockfile. Each peer is identified by its 32-byte Ed25519 public
//! key (`iroh://<64-hex>`), authenticated cryptographically during the TLS 1.3
//! handshake via a self-signed X.509v3 Ed25519 certificate and pinned
//! `ServerCertVerifier`.
//!
//! All protocol parsing (`CasRequest`), bind-address validation, payload
//! bounds, and BLAKE3 digest verification delegate to
//! `crunch_rust_cache_core::cas_http`.
//!
//! Note: `iroh` itself is not yet in `Cargo.lock`; `IrohCasTransport` is a
//! pluggable trait so an `iroh::Endpoint` backend can drop in without changing
//! `CasHttpClient` once `iroh` is added to the vendored lockfile.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
#[cfg(target_os = "linux")]
use std::io;
use std::io::Write;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Command;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;
use std::time::UNIX_EPOCH;

use crunch_rust_cache_core::bao_stream::BAO_CHUNK_GROUP_BYTES;
use crunch_rust_cache_core::bao_stream::BaoChunkRange;
use crunch_rust_cache_core::bao_stream::BaoEncodedFrame;
use crunch_rust_cache_core::bao_stream::BaoGetRequest;
use crunch_rust_cache_core::bao_stream::BaoOutboard;
use crunch_rust_cache_core::bao_stream::BaoStreamDecoder;
use crunch_rust_cache_core::bao_stream::BaoStreamEncoder;
use crunch_rust_cache_core::bao_stream::BaoStreamError;
use crunch_rust_cache_core::bao_stream::BaoVerifiedChunk;
use crunch_rust_cache_core::bao_stream::BaoVerifiedSlice;
use crunch_rust_cache_core::bao_stream::expected_outboard_bytes;
use crunch_rust_cache_core::bao_stream::format_bao_request_line;
use crunch_rust_cache_core::bao_stream::parse_bao_request_line;
use crunch_rust_cache_core::bao_stream::parse_object_id_hash;
use crunch_rust_cache_core::build_singularity::MAX_INLINE_QUIC_PAYLOAD_BYTES;
use crunch_rust_cache_core::cas_http::BoundedPeerConnectTimeout;
use crunch_rust_cache_core::cas_http::CAS_HEALTH_PATH;
use crunch_rust_cache_core::cas_http::CAS_METRICS_PATH;
use crunch_rust_cache_core::cas_http::CasHttpError;
use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::CasRequest;
use crunch_rust_cache_core::cas_http::CasTransportMode;
use crunch_rust_cache_core::cas_http::EXEC_RUSTC_PATH;
use crunch_rust_cache_core::cas_http::IROH_CAS_ALPN;
use crunch_rust_cache_core::cas_http::IROH_ENDPOINT_ID_BYTES;
use crunch_rust_cache_core::cas_http::IROH_URI_SCHEME;
use crunch_rust_cache_core::cas_http::MAX_CAS_OBJECT_BYTES;
use crunch_rust_cache_core::cas_http::MAX_HTTP_REQUEST_LINE_BYTES;
use crunch_rust_cache_core::cas_http::RemoteRustcRequest;
use crunch_rust_cache_core::cas_http::RemoteRustcResponse;
use crunch_rust_cache_core::cas_http::SharedRustCasRoute;
use crunch_rust_cache_core::cas_http::parse_cas_request_line;
use crunch_rust_cache_core::cas_http::parse_iroh_endpoint_hex;
use crunch_rust_cache_core::cas_http::parse_iroh_endpoint_id;
use crunch_rust_cache_core::cas_http::remote_exec_attestation_message;
use crunch_rust_cache_core::cas_http::resolve_iroh_peer_endpoints;
use crunch_rust_cache_core::cas_http::validate_iroh_cas_bind_addr;
use crunch_rust_cache_core::cas_http::validate_payload_size;
use crunch_rust_cache_core::cas_http::verify_object_digest;
use crunch_rust_cache_core::cas_http::verify_remote_rustc_attestation;
use crunch_rust_cache_core::determinism_proof::AR_HEADER_LEN;
use crunch_rust_cache_core::determinism_proof::AR_MAGIC_LEN;
use crunch_rust_cache_core::determinism_proof::SandboxDecision;
use crunch_rust_cache_core::determinism_proof::SandboxFacts;
use crunch_rust_cache_core::determinism_proof::decide_sandbox_admission;
use crunch_rust_cache_core::determinism_proof::validate_ar_exhausted;
use crunch_rust_cache_core::determinism_proof::validate_ar_member_span;
use crunch_rust_cache_core::fleet_peers::FleetCasPeerManifest;
use crunch_rust_cache_core::quic_pool::ALPN_TAG_IROH_CAS_V1;
use crunch_rust_cache_core::quic_pool::MAX_POOLED_QUIC_CONNECTIONS;
use crunch_rust_cache_core::quic_pool::PoolInsertOutcome;
use crunch_rust_cache_core::quic_pool::PoolKey;
use crunch_rust_cache_core::quic_pool::PoolLookupDecision;
use crunch_rust_cache_core::quic_pool::QuicPoolIndex;
use crunch_rust_cache_core::quic_pool::RpcAttemptState;
use crunch_rust_cache_core::quic_pool::RpcNextAction;
use crunch_rust_cache_core::quic_pool::RpcOutcomeClass;
use crunch_rust_cache_core::quic_pool::decide_next_rpc_action;
use ed25519_dalek::Signature;
use ed25519_dalek::Signer;
use ed25519_dalek::SigningKey;
use ed25519_dalek::Verifier;
use ed25519_dalek::VerifyingKey;
use quinn::Endpoint;
use quinn::crypto::rustls::QuicClientConfig;
use quinn::crypto::rustls::QuicServerConfig;
use rustls::CertificateError;
use rustls::DigitallySignedStruct;
use rustls::PeerIncompatible;
use rustls::SignatureScheme;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::client::danger::ServerCertVerified;
use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::CryptoProvider;
use rustls::crypto::verify_tls13_signature;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::PrivateKeyDer;
use rustls_pki_types::PrivatePkcs8KeyDer;
use rustls_pki_types::ServerName;
use rustls_pki_types::UnixTime;
use tempfile::NamedTempFile;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;
use tokio::sync::oneshot;

use crate::cas_server::CasDirectoryStore;
use crate::cas_server::CasHealthStatus;
use crate::cas_server::CasMetrics;
use crate::cas_server::CasServerError;
use crate::cas_server::ErrorBody;
use crate::cas_server::StoredBody;
use crate::cas_server::map_error_status;

/// Environment variable overriding the bounded peer CAS connect/read-through timeout
/// in milliseconds (strictly validated within `[100, 2500]`).
pub const MANTLE_CAS_PEER_TIMEOUT_MS_ENV: &str = "MANTLE_CAS_PEER_TIMEOUT_MS";

/// Per-peer cooldown window after a connect/timeout failure so subsequent lookups
/// skip offline peers immediately in 0ms.
pub const PEER_UNREACHABLE_COOLDOWN: Duration = Duration::from_secs(30);

const DEFAULT_IROH_TIMEOUT: BoundedPeerConnectTimeout = BoundedPeerConnectTimeout::canonical_default();
const IROH_SNI_HOST: &str = "mantle-iroh.local";
const MAX_ALPN_BYTES: usize = 255;

/// Resolve the bounded peer connect / read-through timeout from `MANTLE_CAS_PEER_TIMEOUT_MS`
/// or fall back to [`BoundedPeerConnectTimeout::canonical_default`] (`1500ms`).
///
/// Fails closed if `MANTLE_CAS_PEER_TIMEOUT_MS` is non-UTF-8, non-numeric, `< 100ms`, or `>
/// 2500ms`.
pub fn resolve_peer_connect_timeout_from_env() -> Result<BoundedPeerConnectTimeout, CasServerError> {
    match std::env::var(MANTLE_CAS_PEER_TIMEOUT_MS_ENV) {
        Ok(raw) if !raw.trim().is_empty() => BoundedPeerConnectTimeout::parse_str(&raw).map_err(CasServerError::from),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(DEFAULT_IROH_TIMEOUT),
        Err(std::env::VarError::NotUnicode(_)) => Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(
            "peer-connect-timeout-non-utf8-env".to_string(),
        ))),
    }
}

/// Maximum number of concurrent bidirectional streams serviced on a single
/// Ed25519-authenticated [`QuicAlpnConnection`].
pub const MAX_CONCURRENT_STREAMS_PER_QUIC_CONN: usize = 8;

/// Ed25519 AlgorithmIdentifier DER (`SEQUENCE { OID 1.3.101.112 }`).
const ED25519_ALG_ID_DER: &[u8] = &[0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70];

/// Ed25519 SubjectPublicKeyInfo DER prefix (12 bytes) preceding the 32-byte key.
const ED25519_SPKI_PREFIX: &[u8] = &[0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];

/// Pluggable Iroh/QUIC CAS transport trait for `CasPeerEndpoint::Iroh`.
pub trait IrohCasTransport: Send + Sync + fmt::Debug {
    /// Fetch an object from an Iroh peer over `alpn` and verify its BLAKE3 digest.
    ///
    /// Returns `Ok(None)` when the peer responds with `404 Not Found`.
    /// Fails closed with `CasServerError::Protocol(CasHttpError::DigestMismatch { .. })`
    /// on any BLAKE3 mismatch.
    fn get_object(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        alpn: &str,
        id: &CasObjectId,
    ) -> Result<Option<Vec<u8>>, CasServerError>;

    /// Store an object on an Iroh peer over `alpn`.
    fn put_object(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        alpn: &str,
        id: &CasObjectId,
        bytes: &[u8],
    ) -> Result<(), CasServerError>;

    /// Fetch a shared Rust cache resource (action lookup, candidate claim, signed envelope,
    /// or BLAKE3-verified NAR object) from an Iroh peer over `alpn`.
    ///
    /// Returns `Ok(None)` on `404 Not Found`.
    fn get_shared_rust(
        &self,
        _endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        _alpn: &str,
        _route: &SharedRustCasRoute,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        Ok(None)
    }
}

const MAX_IROH_KEY_FILE_BYTES: usize = 256;

fn parse_iroh_signing_key_bytes(raw: &[u8]) -> Result<SigningKey, CasServerError> {
    if raw.len() > MAX_IROH_KEY_FILE_BYTES {
        return Err(CasServerError::Protocol(CasHttpError::MalformedRequest("iroh-signing-key-too-large".to_string())));
    }
    if raw.len() == IROH_ENDPOINT_ID_BYTES {
        let mut bytes = [0_u8; IROH_ENDPOINT_ID_BYTES];
        bytes.copy_from_slice(raw);
        return Ok(SigningKey::from_bytes(&bytes));
    }
    let text = std::str::from_utf8(raw)
        .map_err(|_| CasServerError::Protocol(CasHttpError::MalformedRequest("iroh-signing-key-non-utf8".to_string())))?
        .trim();
    let decoded = data_encoding::HEXLOWER_PERMISSIVE.decode(text.as_bytes()).map_err(|_| {
        CasServerError::Protocol(CasHttpError::MalformedRequest("iroh-signing-key-invalid-hex".to_string()))
    })?;
    if decoded.len() != IROH_ENDPOINT_ID_BYTES {
        return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
            "iroh-signing-key-invalid-length".to_string(),
        )));
    }
    let mut bytes = [0_u8; IROH_ENDPOINT_ID_BYTES];
    bytes.copy_from_slice(&decoded);
    Ok(SigningKey::from_bytes(&bytes))
}

fn read_iroh_signing_key_file(key_path: &Path) -> Result<SigningKey, CasServerError> {
    let raw = fs::read(key_path).map_err(|source| CasServerError::Io {
        context: format!("read-iroh-signing-key:{}", key_path.display()),
        source,
    })?;
    parse_iroh_signing_key_bytes(&raw)
}

fn read_iroh_signing_key_file_if_present(key_path: &Path) -> Result<Option<SigningKey>, CasServerError> {
    match fs::read(key_path) {
        Ok(raw) => parse_iroh_signing_key_bytes(&raw).map(Some),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(CasServerError::Io {
            context: format!("read-iroh-signing-key:{}", key_path.display()),
            source,
        }),
    }
}

/// Load a persisted Ed25519 signing key (32 raw bytes or 64 lowercase hex chars) from `path`,
/// or generate a fresh CSPRNG key from `/dev/urandom` and atomically persist it with `0600`
/// permissions (unique temp file + `sync_all` + `persist_noclobber` + parent-dir `fsync`) if
/// `path` is `Some`. Concurrent creators never clobber an existing key and converge on the
/// winning on-disk key.
pub fn load_or_generate_iroh_signing_key(path: Option<&std::path::Path>) -> Result<SigningKey, CasServerError> {
    if let Some(key_path) = path
        && let Some(existing) = read_iroh_signing_key_file_if_present(key_path)?
    {
        return Ok(existing);
    }

    let mut seed = [0_u8; IROH_ENDPOINT_ID_BYTES];
    {
        use std::io::Read;
        let mut rng = fs::File::open("/dev/urandom").map_err(|source| CasServerError::Io {
            context: "open-urandom-for-iroh-key".to_string(),
            source,
        })?;
        rng.read_exact(&mut seed).map_err(|source| CasServerError::Io {
            context: "read-urandom-for-iroh-key".to_string(),
            source,
        })?;
    }
    let key = SigningKey::from_bytes(&seed);
    if let Some(key_path) = path {
        let parent_dir =
            key_path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        if parent_dir != Path::new(".") {
            fs::create_dir_all(parent_dir).map_err(|source| CasServerError::Io {
                context: format!("create-iroh-key-dir:{}", parent_dir.display()),
                source,
            })?;
        }
        let encoded = format!("{}\n", data_encoding::HEXLOWER.encode(&seed));
        let mut temp = tempfile::Builder::new()
            .prefix(".iroh-secret-key.")
            .suffix(".tmp")
            .tempfile_in(parent_dir)
            .map_err(|source| CasServerError::Io {
                context: format!("create-iroh-key-temp:{}", parent_dir.display()),
                source,
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|source| CasServerError::Io {
                    context: format!("chmod-iroh-signing-key-temp:{}", key_path.display()),
                    source,
                })?;
        }
        temp.as_file_mut().write_all(encoded.as_bytes()).map_err(|source| CasServerError::Io {
            context: format!("write-iroh-signing-key-temp:{}", key_path.display()),
            source,
        })?;
        temp.as_file().sync_all().map_err(|source| CasServerError::Io {
            context: format!("sync-iroh-signing-key-temp:{}", key_path.display()),
            source,
        })?;
        match temp.persist_noclobber(key_path) {
            Ok(_) => {
                fs::File::open(parent_dir).and_then(|dir| dir.sync_all()).map_err(|source| CasServerError::Io {
                    context: format!("sync-iroh-key-dir:{}", parent_dir.display()),
                    source,
                })?;
            }
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                drop(err.file);
                return read_iroh_signing_key_file(key_path);
            }
            Err(err) => {
                return Err(CasServerError::Io {
                    context: format!("persist-iroh-signing-key:{}", key_path.display()),
                    source: err.error,
                });
            }
        }
    }
    Ok(key)
}

/// QUIC/TLS 1.3 CAS server authenticated by an Ed25519 identity over ALPN `/onix/mantle-cas/1`.
pub struct CasIrohServer {
    bind_addr: SocketAddrV4,
    endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
    signing_key: Arc<SigningKey>,
    server_config: quinn::ServerConfig,
    store: CasDirectoryStore,
    metrics: Arc<CasMetrics>,
}

impl CasIrohServer {
    /// Validate `addr` against private LAN (RFC 1918), Tailscale CGNAT, or loopback
    /// policy and prepare a QUIC CAS server authenticated by `signing_key`.
    pub fn bind(addr: SocketAddr, store_root: PathBuf, signing_key: &SigningKey) -> Result<Self, CasServerError> {
        Self::bind_with_metrics(addr, store_root, signing_key, Arc::new(CasMetrics::new()))
    }

    /// Validate `addr` against private LAN (RFC 1918), Tailscale CGNAT, or loopback
    /// policy and prepare a QUIC CAS server sharing `metrics` with a companion
    /// `CasHttpServer`.
    pub fn bind_with_metrics(
        addr: SocketAddr,
        store_root: PathBuf,
        signing_key: &SigningKey,
        metrics: Arc<CasMetrics>,
    ) -> Result<Self, CasServerError> {
        let bind_addr = validate_iroh_cas_bind_addr(addr)?;
        let store = CasDirectoryStore::open(store_root)?;
        let endpoint_id = signing_key.verifying_key().to_bytes();
        let signing_key_owned = Arc::new(SigningKey::from_bytes(&signing_key.to_bytes()));
        let server_config = build_quinn_server_config(signing_key)?;
        Ok(Self {
            bind_addr,
            endpoint_id,
            signing_key: signing_key_owned,
            server_config,
            store,
            metrics,
        })
    }

    /// Return the 32-byte Ed25519 endpoint ID for this server.
    #[must_use]
    pub const fn endpoint_id(&self) -> [u8; IROH_ENDPOINT_ID_BYTES] {
        self.endpoint_id
    }

    /// Return the canonical `iroh://<64-hex>` URI for this server.
    #[must_use]
    pub fn iroh_uri(&self) -> String {
        format_iroh_uri(&self.endpoint_id)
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

    /// Spawn the QUIC accept loop on a dedicated background Tokio runtime thread.
    pub fn spawn(self) -> Result<CasIrohServerHandle, CasServerError> {
        let bind_addr = self.bind_addr;
        let endpoint_id = self.endpoint_id;
        let signing_key = self.signing_key;
        let server_config = self.server_config;
        let store = self.store;
        let metrics = Arc::clone(&self.metrics);
        let metrics_worker = self.metrics;

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<SocketAddrV4, CasServerError>>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let join = thread::Builder::new()
            .name("mantle-cas-iroh".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(source) => {
                        let _ = ready_tx.send(Err(CasServerError::Io {
                            context: "create-iroh-server-runtime".to_string(),
                            source,
                        }));
                        return;
                    }
                };

                runtime.block_on(async move {
                    let endpoint = match Endpoint::server(server_config, SocketAddr::V4(bind_addr)) {
                        Ok(ep) => ep,
                        Err(source) => {
                            let _ = ready_tx.send(Err(CasServerError::Io {
                                context: format!("bind-iroh-quic-endpoint:{bind_addr}"),
                                source,
                            }));
                            return;
                        }
                    };
                    let bound = match endpoint.local_addr() {
                        Ok(addr) => match validate_iroh_cas_bind_addr(addr) {
                            Ok(v4) => v4,
                            Err(err) => {
                                let _ = ready_tx.send(Err(CasServerError::Protocol(err)));
                                return;
                            }
                        },
                        Err(source) => {
                            let _ = ready_tx.send(Err(CasServerError::Io {
                                context: "iroh-endpoint-local-addr".to_string(),
                                source,
                            }));
                            return;
                        }
                    };
                    let _ = ready_tx.send(Ok(bound));

                    let mut shutdown_rx = shutdown_rx;
                    loop {
                        tokio::select! {
                            _ = &mut shutdown_rx => {
                                endpoint.close(0u32.into(), b"shutdown");
                                break;
                            }
                            incoming = endpoint.accept() => {
                                let Some(incoming) = incoming else {
                                    break;
                                };
                                let conn_store = store.clone();
                                let conn_metrics = Arc::clone(&metrics_worker);
                                let conn_signing_key = Arc::clone(&signing_key);
                                tokio::spawn(async move {
                                    if let Ok(connection) = incoming.await {
                                        handle_quic_connection(connection, conn_store, conn_metrics, conn_signing_key)
                                            .await;
                                    }
                                });
                            }
                        }
                    }
                    endpoint.wait_idle().await;
                });
            })
            .map_err(|source| CasServerError::Io {
                context: "spawn-cas-iroh-thread".to_string(),
                source,
            })?;

        let local_addr = ready_rx.recv().map_err(|_| CasServerError::Io {
            context: "iroh-server-startup-channel-closed".to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "iroh server thread exited before reporting bound address",
            ),
        })??;

        Ok(CasIrohServerHandle {
            local_addr,
            endpoint_id,
            metrics,
            shutdown_tx: Some(shutdown_tx),
            join: Some(join),
        })
    }
}

/// Handle to a running background `CasIrohServer`. Shuts down cleanly on drop.
pub struct CasIrohServerHandle {
    local_addr: SocketAddrV4,
    endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
    metrics: Arc<CasMetrics>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl CasIrohServerHandle {
    /// Return the bound UDP socket address of the QUIC endpoint.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddrV4 {
        self.local_addr
    }

    /// Return the 32-byte Ed25519 endpoint ID of this server.
    #[must_use]
    pub const fn endpoint_id(&self) -> [u8; IROH_ENDPOINT_ID_BYTES] {
        self.endpoint_id
    }

    /// Return the canonical `iroh://<64-hex>` URI for this server.
    #[must_use]
    pub fn iroh_uri(&self) -> String {
        format_iroh_uri(&self.endpoint_id)
    }

    /// Return the shared atomic metrics counters for this server.
    #[must_use]
    pub const fn metrics(&self) -> &Arc<CasMetrics> {
        &self.metrics
    }

    /// Signal shutdown and join the background QUIC server thread.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CasIrohServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Live QUIC connection pool shell synchronized in strict 1:1 slot order with the
/// Verus-verified [`QuicPoolIndex`] pure state machine.
struct QuicConnectionPool {
    index: Option<QuicPoolIndex>,
    conns: Vec<quinn::Connection>,
}

impl QuicConnectionPool {
    fn new(capacity: usize) -> Self {
        Self {
            index: Some(QuicPoolIndex::new(capacity)),
            conns: Vec::new(),
        }
    }

    fn len(&self) -> usize {
        self.conns.len()
    }

    fn take_live(&mut self, key: PoolKey) -> Option<(quinn::Connection, u64)> {
        let index = self.index.take().expect("quic pool index must be present");
        let (next_index, decision) = index.lookup_and_touch(key);
        self.index = Some(next_index);
        match decision {
            PoolLookupDecision::DialFresh => None,
            PoolLookupDecision::Reuse { slot_idx, conn_id } => {
                debug_assert_eq!(self.conns.len(), self.index.as_ref().map_or(0, QuicPoolIndex::len));
                let conn = self.conns[slot_idx].clone();
                if conn.close_reason().is_some() {
                    self.evict_matching(key, conn_id);
                    None
                } else {
                    Some((conn, conn_id))
                }
            }
        }
    }

    fn insert_or_replace(&mut self, key: PoolKey, conn: quinn::Connection) -> u64 {
        let conn_id = u64::try_from(conn.stable_id()).unwrap_or(u64::MAX);
        let index = self.index.take().expect("quic pool index must be present");
        let (next_index, outcome) = index.insert_or_replace(key, conn_id);
        self.index = Some(next_index);
        match outcome {
            PoolInsertOutcome::DuplicateConnIdRejected => {}
            PoolInsertOutcome::Inserted { slot_idx } => {
                debug_assert_eq!(slot_idx, self.conns.len());
                self.conns.push(conn);
            }
            PoolInsertOutcome::Replaced { slot_idx, .. }
            | PoolInsertOutcome::EvictedLruAndInserted { slot_idx, .. } => {
                let evicted = std::mem::replace(&mut self.conns[slot_idx], conn);
                evicted.close(0u32.into(), b"pool-evicted");
            }
        }
        debug_assert_eq!(self.conns.len(), self.index.as_ref().map_or(0, QuicPoolIndex::len));
        conn_id
    }

    fn evict_matching(&mut self, key: PoolKey, conn_id: u64) {
        let index = self.index.take().expect("quic pool index must be present");
        let (next_index, removed_idx) = index.evict_matching(key, conn_id);
        self.index = Some(next_index);
        if let Some(idx) = removed_idx {
            let evicted = self.conns.remove(idx);
            evicted.close(0u32.into(), b"pool-evict-matching");
        }
        debug_assert_eq!(self.conns.len(), self.index.as_ref().map_or(0, QuicPoolIndex::len));
    }

    fn evict_endpoint_mismatch(&mut self, endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES], new_addr: SocketAddrV4) {
        let (hi, lo) = split_endpoint_id_u128(endpoint_id);
        let ipv4_bits = u32::from(*new_addr.ip());
        let port = new_addr.port();
        let index = self.index.take().expect("quic pool index must be present");
        let (next_index, removed_indices) = index.evict_endpoint_mismatch(hi, lo, ipv4_bits, port);
        self.index = Some(next_index);
        for idx in removed_indices {
            let evicted = self.conns.remove(idx);
            evicted.close(0u32.into(), b"peer-addr-changed");
        }
        debug_assert_eq!(self.conns.len(), self.index.as_ref().map_or(0, QuicPoolIndex::len));
    }

    fn close_all(&mut self) {
        for conn in self.conns.drain(..) {
            conn.close(0u32.into(), b"client-drop");
        }
        if let Some(index) = self.index.take() {
            self.index = Some(index.clear());
        }
        debug_assert_eq!(self.conns.len(), 0);
    }
}

fn split_endpoint_id_u128(endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES]) -> (u128, u128) {
    let mut hi_bytes = [0_u8; 16];
    let mut lo_bytes = [0_u8; 16];
    hi_bytes.copy_from_slice(&endpoint_id[..16]);
    lo_bytes.copy_from_slice(&endpoint_id[16..]);
    (u128::from_be_bytes(hi_bytes), u128::from_be_bytes(lo_bytes))
}

fn build_pool_key(endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES], peer_addr: SocketAddrV4, alpn_tag: u8) -> PoolKey {
    let (hi, lo) = split_endpoint_id_u128(endpoint_id);
    PoolKey::new(hi, lo, u32::from(*peer_addr.ip()), peer_addr.port(), alpn_tag)
}

/// Real QUIC/TLS 1.3 CAS client authenticating peers by 32-byte Ed25519 endpoint ID
/// over ALPN `/onix/mantle-cas/1`, pooling live handshaked connections via the
/// Verus-verified [`QuicPoolIndex`] state machine.
pub struct CasIrohClient {
    timeout: Duration,
    peers: RwLock<BTreeMap<[u8; IROH_ENDPOINT_ID_BYTES], SocketAddrV4>>,
    unreachable_cooldowns: RwLock<BTreeMap<[u8; IROH_ENDPOINT_ID_BYTES], Instant>>,
    pool: Mutex<QuicConnectionPool>,
    endpoint: Endpoint,
    handshakes_total: AtomicU64,
    pool_hits_total: AtomicU64,
    runtime: tokio::runtime::Runtime,
}

impl fmt::Debug for CasIrohClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let peer_count = self.peers.read().map(|map| map.len()).unwrap_or(0);
        let cooldown_count = self.unreachable_cooldowns.read().map(|map| map.len()).unwrap_or(0);
        let pooled_count = self.pool.lock().map(|pool| pool.len()).unwrap_or(0);
        f.debug_struct("CasIrohClient")
            .field("timeout", &self.timeout)
            .field("peer_count", &peer_count)
            .field("cooldown_count", &cooldown_count)
            .field("pooled_count", &pooled_count)
            .field("handshakes_total", &self.handshake_count())
            .field("pool_hits_total", &self.pool_hit_count())
            .finish()
    }
}

impl Drop for CasIrohClient {
    fn drop(&mut self) {
        if let Ok(mut pool) = self.pool.lock() {
            pool.close_all();
        }
        self.endpoint.close(0u32.into(), b"client-drop");
    }
}

impl CasIrohClient {
    /// Create a new QUIC CAS client with a persistent UDP endpoint and a 1-worker
    /// background Tokio reactor keeping pooled connections alive across requests.
    pub fn new(timeout: Duration) -> Result<Self, CasServerError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("mantle-iroh-client")
            .enable_all()
            .build()
            .map_err(|source| CasServerError::Io {
                context: "create-iroh-client-runtime".to_string(),
                source,
            })?;
        let endpoint = {
            let _guard = runtime.enter();
            let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
            Endpoint::client(bind_addr).map_err(|source| CasServerError::Io {
                context: "bind-iroh-client-udp".to_string(),
                source,
            })?
        };
        Ok(Self {
            timeout,
            peers: RwLock::new(BTreeMap::new()),
            unreachable_cooldowns: RwLock::new(BTreeMap::new()),
            pool: Mutex::new(QuicConnectionPool::new(MAX_POOLED_QUIC_CONNECTIONS)),
            endpoint,
            handshakes_total: AtomicU64::new(0),
            pool_hits_total: AtomicU64::new(0),
            runtime,
        })
    }

    /// Create a new QUIC CAS client using a compile-time sealed [`BoundedPeerConnectTimeout`].
    pub fn with_bounded_timeout(timeout: BoundedPeerConnectTimeout) -> Result<Self, CasServerError> {
        Self::new(timeout.as_duration())
    }

    /// Create a new QUIC CAS client with the bounded default timeout (`1500ms`, or
    /// `MANTLE_CAS_PEER_TIMEOUT_MS` strictly validated in `[100, 2500]`).
    pub fn with_default_timeout() -> Result<Self, CasServerError> {
        let bounded = resolve_peer_connect_timeout_from_env()?;
        Self::with_bounded_timeout(bounded)
    }

    /// Return the configured peer connect / RPC timeout.
    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Return `true` iff `endpoint_id` is currently within its 30-second unreachable cooldown
    /// window.
    #[must_use]
    pub fn peer_in_cooldown(&self, endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES]) -> bool {
        self.is_peer_in_cooldown(endpoint_id)
    }

    fn is_peer_in_cooldown(&self, endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES]) -> bool {
        let Ok(guard) = self.unreachable_cooldowns.read() else {
            return false;
        };
        let Some(&tripped_at) = guard.get(endpoint_id) else {
            return false;
        };
        Instant::now().saturating_duration_since(tripped_at) < PEER_UNREACHABLE_COOLDOWN
    }

    fn record_peer_unreachable(&self, endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES]) {
        if let Ok(mut guard) = self.unreachable_cooldowns.write() {
            let _ = guard.insert(*endpoint_id, Instant::now());
        }
    }

    fn clear_peer_cooldown(&self, endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES]) {
        let has_entry = self.unreachable_cooldowns.read().map(|guard| guard.contains_key(endpoint_id)).unwrap_or(false);
        if has_entry && let Ok(mut guard) = self.unreachable_cooldowns.write() {
            let _ = guard.remove(endpoint_id);
        }
    }

    fn is_connect_or_timeout_error(err: &CasServerError) -> bool {
        match err {
            CasServerError::Io { context, source } => {
                matches!(
                    source.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::NotConnected
                        | std::io::ErrorKind::HostUnreachable
                        | std::io::ErrorKind::NetworkUnreachable
                        | std::io::ErrorKind::AddrNotAvailable
                ) || context.starts_with("iroh-quic-timeout:")
                    || context.starts_with("iroh-quic-handshake:")
                    || context.starts_with("iroh-quic-connect-init:")
            }
            CasServerError::Protocol(_) | CasServerError::RemoteStatus { .. } => false,
        }
    }

    /// Return the total number of TLS 1.3 / Ed25519 QUIC handshakes dialed by this client.
    #[must_use]
    pub fn handshake_count(&self) -> u64 {
        self.handshakes_total.load(Ordering::Relaxed)
    }

    /// Return the total number of warm pooled connection reuses (0-handshake hits).
    #[must_use]
    pub fn pool_hit_count(&self) -> u64 {
        self.pool_hits_total.load(Ordering::Relaxed)
    }

    /// Register a peer's 32-byte Ed25519 endpoint ID and private LAN / Tailscale / loopback
    /// UDP socket address. Evicts any stale pooled connection pinned to a prior address.
    pub fn register_peer(
        &self,
        endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
        addr: SocketAddr,
    ) -> Result<(), CasServerError> {
        let validated = validate_iroh_cas_bind_addr(addr)?;
        let addr_changed = {
            let mut guard = self.peers.write().map_err(|_| CasServerError::Io {
                context: "iroh-peer-map-lock-poisoned".to_string(),
                source: std::io::Error::other("peer map lock poisoned"),
            })?;
            let prev = guard.insert(endpoint_id, validated);
            prev != Some(validated)
        };
        if addr_changed {
            self.clear_peer_cooldown(&endpoint_id);
        }
        if let Ok(mut pool) = self.pool.lock() {
            pool.evict_endpoint_mismatch(&endpoint_id, validated);
        }
        Ok(())
    }

    /// Fetch and decode `GET /v1/cas/health` from an Iroh peer.
    pub fn health_status(&self, endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES]) -> Result<CasHealthStatus, CasServerError> {
        let (status, body) = self.send_quic_request(endpoint_id, IROH_CAS_ALPN, "GET", CAS_HEALTH_PATH, &[])?;
        if status == 200 {
            return serde_json::from_slice::<CasHealthStatus>(&body).map_err(|err| {
                CasServerError::Protocol(CasHttpError::MalformedRequest(format!("invalid-iroh-health-json:{err}")))
            });
        }
        Err(map_error_status(status, &body))
    }

    /// Fetch Prometheus metrics text from `GET /v1/cas/metrics` over QUIC.
    pub fn metrics_text(&self, endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES]) -> Result<String, CasServerError> {
        let (status, body) = self.send_quic_request(endpoint_id, IROH_CAS_ALPN, "GET", CAS_METRICS_PATH, &[])?;
        if status == 200 {
            return String::from_utf8(body).map_err(|_| {
                CasServerError::Protocol(CasHttpError::MalformedRequest("non-utf8-iroh-metrics-body".to_string()))
            });
        }
        Err(map_error_status(status, &body))
    }

    /// Fetch a Verus-validated keyed metadata JSON record (`narinfo`, `eval-cache`, `rustc-cache`)
    /// over the pooled Ed25519-pinned QUIC connection. Returns `Ok(None)` on 404.
    pub fn get_keyed_json(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        alpn: &str,
        namespace: crunch_rust_cache_core::cas_http::CasKeyedNamespace,
        key: &str,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        let path = namespace.canonical_path(key);
        let (status, body) = self.send_quic_request(endpoint_id, alpn, "GET", &path, &[])?;
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            return Err(map_error_status(status, &body));
        }
        Ok(Some(body))
    }

    /// Store a Verus-validated keyed metadata JSON record (`narinfo`, `eval-cache`, `rustc-cache`)
    /// over the pooled Ed25519-pinned QUIC connection.
    pub fn put_keyed_json(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        alpn: &str,
        namespace: crunch_rust_cache_core::cas_http::CasKeyedNamespace,
        key: &str,
        bytes: &[u8],
    ) -> Result<(), CasServerError> {
        let path = namespace.canonical_path(key);
        let (status, body) = self.send_quic_request(endpoint_id, alpn, "PUT", &path, bytes)?;
        if status == 200 || status == 201 {
            return Ok(());
        }
        Err(map_error_status(status, &body))
    }

    /// Execute a 0-RTT inline QUIC remote `rustc` action (`POST /v1/exec/rustc`) over the
    /// Verus-verified pooled Ed25519 QUIC connection.
    ///
    /// Fails closed on any BLAKE3 artifact digest mismatch or Ed25519 attestation signature
    /// mismatch against the pinned peer identity (`peer_node_id`).
    pub fn exec_rustc_action(
        &self,
        peer_node_id: &str,
        direct_addr: Option<&str>,
        req: &RemoteRustcRequest,
    ) -> Result<RemoteRustcResponse, String> {
        let endpoint_id = if peer_node_id.starts_with(IROH_URI_SCHEME) {
            parse_iroh_endpoint_id(peer_node_id)
        } else {
            parse_iroh_endpoint_hex(peer_node_id)
        }
        .map_err(|err| err.to_string())?;

        if let Some(raw_addr) = direct_addr {
            let addr =
                SocketAddr::from_str(raw_addr).map_err(|err| format!("invalid direct_addr '{raw_addr}': {err}"))?;
            self.register_peer(endpoint_id, addr).map_err(|err| err.to_string())?;
        }

        let _validated = req.validate_and_decode().map_err(|err| err.to_string())?;
        let req_bytes = serde_json::to_vec(req).map_err(|err| format!("serialize remote-exec request: {err}"))?;
        let (status, body) = self
            .send_quic_request(&endpoint_id, IROH_CAS_ALPN, "POST", EXEC_RUSTC_PATH, &req_bytes)
            .map_err(|err| err.to_string())?;
        if status != 200 {
            return Err(map_error_status(status, &body).to_string());
        }

        let resp: RemoteRustcResponse = serde_json::from_slice(&body)
            .map_err(|err| format!("remote-exec-integrity-failed:invalid-response-json:{err}"))?;
        if resp.crate_name != req.crate_name {
            return Err(format!(
                "remote-exec-integrity-failed:crate-name-mismatch:expected={}:actual={}",
                req.crate_name, resp.crate_name
            ));
        }
        let _verified_bytes = verify_remote_rustc_attestation(&endpoint_id, &resp)
            .map_err(|err| format!("remote-exec-integrity-failed:{err}"))?;
        Ok(resp)
    }

    /// Fetch an entire object over Ed25519-pinned Iroh QUIC (`/onix/mantle-cas/1`)
    /// using Bao-tree 16 KiB verified streaming.
    ///
    /// Every 16 KiB chunk group is cryptographically verified against `object_id`
    /// as it arrives off the QUIC stream. Any single-bit corruption fails closed
    /// immediately mid-stream before the transfer completes.
    ///
    /// Returns `Ok(None)` when the peer responds with `404 Not Found`.
    pub fn fetch_verified_stream(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        object_id: &CasObjectId,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        let Some(slice) = self.fetch_verified_range(endpoint_id, object_id, BaoChunkRange::all())? else {
            return Ok(None);
        };
        validate_payload_size(slice.data.len())?;
        verify_object_digest(object_id, &slice.data)?;
        Ok(Some(slice.data))
    }

    /// Fetch a 16 KiB chunk-group range over Ed25519-pinned Iroh QUIC
    /// (`/onix/mantle-cas/1`), verifying every 16 KiB chunk group against the
    /// object's BLAKE3 Merkle root (`object_id`) as it arrives.
    ///
    /// Returns `Ok(None)` when the peer responds with `404 Not Found`.
    pub fn fetch_verified_range(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        object_id: &CasObjectId,
        chunk_range: BaoChunkRange,
    ) -> Result<Option<BaoVerifiedSlice>, CasServerError> {
        let mut data = Vec::new();
        let mut verified_groups = Vec::new();
        let mut first_offset: Option<u64> = None;

        let Some(total_len) = self.fetch_verified_range_with_handler(endpoint_id, object_id, chunk_range, |chunk| {
            if first_offset.is_none() {
                first_offset = Some(chunk.byte_offset);
            }
            if !chunk.data.is_empty() {
                verified_groups.push(chunk.group_index);
                data.extend_from_slice(&chunk.data);
            }
            Ok(())
        })?
        else {
            return Ok(None);
        };

        let canonical_range = chunk_range.validate_for_len(total_len).map_err(map_bao_error)?;
        let (expected_start, expected_end) = canonical_range.byte_bounds(total_len).map_err(map_bao_error)?;
        let expected_len = expected_end.saturating_sub(expected_start);
        let actual_len = u64::try_from(data.len()).unwrap_or(u64::MAX);
        if actual_len != expected_len {
            return Err(map_bao_error(BaoStreamError::DataLengthMismatch {
                expected: expected_len,
                actual: actual_len,
            }));
        }

        Ok(Some(BaoVerifiedSlice {
            total_len,
            range: canonical_range,
            byte_offset: first_offset.unwrap_or(expected_start),
            data,
            verified_groups,
        }))
    }

    /// Stream-verify a 16 KiB chunk-group range over Ed25519-pinned Iroh QUIC,
    /// invoking `on_chunk` as soon as each 16 KiB chunk group passes BLAKE3
    /// Merkle verification.
    ///
    /// Returns `Ok(None)` on `404 Not Found`, or `Ok(Some(total_len))` once all
    /// chunks in `chunk_range` have been verified and EOF confirmed.
    pub fn fetch_verified_range_with_handler<F>(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        object_id: &CasObjectId,
        chunk_range: BaoChunkRange,
        mut on_chunk: F,
    ) -> Result<Option<u64>, CasServerError>
    where
        F: FnMut(BaoVerifiedChunk) -> Result<(), BaoStreamError>,
    {
        let expected_root = parse_object_id_hash(object_id).map_err(map_bao_error)?;
        let peer_addr = self.resolve_peer(endpoint_id)?;
        if self.is_peer_in_cooldown(endpoint_id) {
            return Err(CasServerError::Io {
                context: format!("iroh-peer-circuit-open:{peer_addr}"),
                source: std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "iroh peer in 30s unreachable cooldown",
                ),
            });
        }
        let pool_key = build_pool_key(endpoint_id, peer_addr, ALPN_TAG_IROH_CAS_V1);
        let timeout = self.timeout;
        let request_line = format_bao_request_line(object_id, chunk_range);

        let outcome = self.runtime.block_on(async {
            tokio::time::timeout(timeout, async {
                let (mut conn, mut conn_id, mut state) =
                    self.acquire_pooled_connection(endpoint_id, peer_addr, IROH_CAS_ALPN, pool_key).await?;

                loop {
                    let mut emitted_any_chunk = false;
                    let attempt_result: Result<Option<u64>, CasServerError> = async {
                        let (mut send, mut recv) = conn.open_bi().await.map_err(|err| CasServerError::Io {
                            context: format!("iroh-quic-open-bi:{peer_addr}"),
                            source: std::io::Error::other(err.to_string()),
                        })?;

                        write_framed_request(&mut send, request_line.as_bytes(), &[]).await?;
                        let res = read_bao_verified_response(&mut recv, expected_root, chunk_range, &mut |chunk| {
                            emitted_any_chunk = true;
                            on_chunk(chunk)
                        })
                        .await;
                        if res.is_err() {
                            let _ = recv.stop(1u32.into());
                        }
                        res
                    }
                    .await;

                    let outcome_class = match &attempt_result {
                        Ok(Some(_)) => RpcOutcomeClass::Success,
                        Ok(None) => RpcOutcomeClass::NotFound,
                        Err(CasServerError::Protocol(_)) => RpcOutcomeClass::ProtocolOrIntegrityFailure,
                        Err(CasServerError::RemoteStatus { .. }) => RpcOutcomeClass::ServerApplicationError,
                        Err(CasServerError::Io { .. }) if emitted_any_chunk => {
                            RpcOutcomeClass::ProtocolOrIntegrityFailure
                        }
                        Err(CasServerError::Io { .. }) => RpcOutcomeClass::TransportFailure,
                    };

                    match decide_next_rpc_action(state, outcome_class) {
                        RpcNextAction::Finish => return attempt_result,
                        RpcNextAction::FailClosed => return attempt_result,
                        RpcNextAction::FailClosedAndEvict => {
                            conn.close(1u32.into(), b"bao-verify-failed");
                            self.evict_pooled_connection(pool_key, conn_id);
                            return attempt_result;
                        }
                        RpcNextAction::EvictAndDialRetry => {
                            conn.close(0u32.into(), b"stale-evict");
                            self.evict_pooled_connection(pool_key, conn_id);
                            let (fresh_conn, fresh_id) =
                                self.dial_and_pool_connection(endpoint_id, peer_addr, IROH_CAS_ALPN, pool_key).await?;
                            conn = fresh_conn;
                            conn_id = fresh_id;
                            state = RpcAttemptState::after_stale_retry_dial();
                        }
                    }
                }
            })
            .await
            .map_err(|_| CasServerError::Io {
                context: format!("iroh-quic-timeout:{peer_addr}"),
                source: std::io::Error::new(std::io::ErrorKind::TimedOut, "iroh quic request timed out"),
            })?
        });
        match &outcome {
            Ok(_) => self.clear_peer_cooldown(endpoint_id),
            Err(err) if Self::is_connect_or_timeout_error(err) => self.record_peer_unreachable(endpoint_id),
            Err(_) => {}
        }
        outcome
    }

    fn resolve_peer(&self, endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES]) -> Result<SocketAddrV4, CasServerError> {
        let guard = self.peers.read().map_err(|_| CasServerError::Io {
            context: "iroh-peer-map-lock-poisoned".to_string(),
            source: std::io::Error::other("peer map lock poisoned"),
        })?;
        guard.get(endpoint_id).copied().ok_or_else(|| CasServerError::Io {
            context: format!("iroh-peer-unresolved:{}", format_iroh_uri(endpoint_id)),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "iroh peer address not registered"),
        })
    }

    fn evict_pooled_connection(&self, key: PoolKey, conn_id: u64) {
        if let Ok(mut pool) = self.pool.lock() {
            pool.evict_matching(key, conn_id);
        }
    }

    async fn dial_and_pool_connection(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        peer_addr: SocketAddrV4,
        alpn: &str,
        key: PoolKey,
    ) -> Result<(quinn::Connection, u64), CasServerError> {
        let client_config = build_quinn_client_config(*endpoint_id, alpn)?;
        let connecting =
            self.endpoint.connect_with(client_config, SocketAddr::V4(peer_addr), IROH_SNI_HOST).map_err(|err| {
                CasServerError::Io {
                    context: format!("iroh-quic-connect-init:{peer_addr}"),
                    source: std::io::Error::other(err.to_string()),
                }
            })?;
        let connection = connecting.await.map_err(|err| CasServerError::Io {
            context: format!("iroh-quic-handshake:{peer_addr}"),
            source: std::io::Error::new(std::io::ErrorKind::ConnectionRefused, err.to_string()),
        })?;
        self.handshakes_total.fetch_add(1, Ordering::Relaxed);
        let conn_id = {
            let mut pool = self.pool.lock().map_err(|_| CasServerError::Io {
                context: "iroh-pool-lock-poisoned".to_string(),
                source: std::io::Error::other("quic pool lock poisoned"),
            })?;
            pool.insert_or_replace(key, connection.clone())
        };
        Ok((connection, conn_id))
    }

    async fn acquire_pooled_connection(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        peer_addr: SocketAddrV4,
        alpn: &str,
        key: PoolKey,
    ) -> Result<(quinn::Connection, u64, RpcAttemptState), CasServerError> {
        let cached = {
            let mut pool = self.pool.lock().map_err(|_| CasServerError::Io {
                context: "iroh-pool-lock-poisoned".to_string(),
                source: std::io::Error::other("quic pool lock poisoned"),
            })?;
            pool.take_live(key)
        };
        if let Some((conn, conn_id)) = cached {
            self.pool_hits_total.fetch_add(1, Ordering::Relaxed);
            return Ok((conn, conn_id, RpcAttemptState::start_pool_hit()));
        }
        let (conn, conn_id) = self.dial_and_pool_connection(endpoint_id, peer_addr, alpn, key).await?;
        Ok((conn, conn_id, RpcAttemptState::start_cold_dial()))
    }

    fn send_quic_request(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        alpn: &str,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), CasServerError> {
        if alpn != IROH_CAS_ALPN {
            return Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(format!(
                "unsupported-iroh-alpn:{alpn}"
            ))));
        }
        let peer_addr = self.resolve_peer(endpoint_id)?;
        if self.is_peer_in_cooldown(endpoint_id) {
            return Err(CasServerError::Io {
                context: format!("iroh-peer-circuit-open:{peer_addr}"),
                source: std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "iroh peer in 30s unreachable cooldown",
                ),
            });
        }
        let pool_key = build_pool_key(endpoint_id, peer_addr, ALPN_TAG_IROH_CAS_V1);
        let timeout = self.timeout;
        let request_line = format!("{method} {path} HTTP/1.1\r\n");

        let outcome = self.runtime.block_on(async {
            tokio::time::timeout(timeout, async {
                let (mut conn, mut conn_id, mut state) =
                    self.acquire_pooled_connection(endpoint_id, peer_addr, alpn, pool_key).await?;

                loop {
                    let attempt_result: Result<(u16, Vec<u8>), CasServerError> = async {
                        let (mut send, mut recv) = conn.open_bi().await.map_err(|err| CasServerError::Io {
                            context: format!("iroh-quic-open-bi:{peer_addr}"),
                            source: std::io::Error::other(err.to_string()),
                        })?;
                        write_framed_request(&mut send, request_line.as_bytes(), body).await?;
                        read_framed_response(&mut recv).await
                    }
                    .await;

                    let outcome_class = match &attempt_result {
                        Ok((status, _)) if (200..300).contains(status) => RpcOutcomeClass::Success,
                        Ok((404, _)) => RpcOutcomeClass::NotFound,
                        Ok(_) => RpcOutcomeClass::ServerApplicationError,
                        Err(CasServerError::Protocol(_)) => RpcOutcomeClass::ProtocolOrIntegrityFailure,
                        Err(CasServerError::RemoteStatus { .. }) => RpcOutcomeClass::ServerApplicationError,
                        Err(CasServerError::Io { .. }) => RpcOutcomeClass::TransportFailure,
                    };

                    match decide_next_rpc_action(state, outcome_class) {
                        RpcNextAction::Finish | RpcNextAction::FailClosed => return attempt_result,
                        RpcNextAction::FailClosedAndEvict => {
                            conn.close(1u32.into(), b"rpc-fail-closed");
                            self.evict_pooled_connection(pool_key, conn_id);
                            return attempt_result;
                        }
                        RpcNextAction::EvictAndDialRetry => {
                            conn.close(0u32.into(), b"stale-evict");
                            self.evict_pooled_connection(pool_key, conn_id);
                            let (fresh_conn, fresh_id) =
                                self.dial_and_pool_connection(endpoint_id, peer_addr, alpn, pool_key).await?;
                            conn = fresh_conn;
                            conn_id = fresh_id;
                            state = RpcAttemptState::after_stale_retry_dial();
                        }
                    }
                }
            })
            .await
            .map_err(|_| CasServerError::Io {
                context: format!("iroh-quic-timeout:{peer_addr}"),
                source: std::io::Error::new(std::io::ErrorKind::TimedOut, "iroh quic request timed out"),
            })?
        });
        match &outcome {
            Ok(_) => self.clear_peer_cooldown(endpoint_id),
            Err(err) if Self::is_connect_or_timeout_error(err) => self.record_peer_unreachable(endpoint_id),
            Err(_) => {}
        }
        outcome
    }
}

impl IrohCasTransport for CasIrohClient {
    fn get_object(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        alpn: &str,
        id: &CasObjectId,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        let path = id.object_path();
        let (status, body) = self.send_quic_request(endpoint_id, alpn, "GET", &path, &[])?;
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

    fn put_object(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        alpn: &str,
        id: &CasObjectId,
        bytes: &[u8],
    ) -> Result<(), CasServerError> {
        validate_payload_size(bytes.len())?;
        let path = id.object_path();
        let (status, body) = self.send_quic_request(endpoint_id, alpn, "PUT", &path, bytes)?;
        if status == 200 || status == 201 {
            return Ok(());
        }
        Err(map_error_status(status, &body))
    }

    fn get_shared_rust(
        &self,
        endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
        alpn: &str,
        route: &SharedRustCasRoute,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        let path = route.canonical_path();
        let (status, body) = self.send_quic_request(endpoint_id, alpn, "GET", &path, &[])?;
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
}

/// Build a `CasIrohClient` pre-populated with all remote `iroh://<64-hex>` peers from `manifest`
/// (excluding `local_host`) whose `address` resolves to a validated private LAN (RFC 1918),
/// Tailscale CGNAT, or loopback IPv4 socket address (`peer.address` +
/// `peer.iroh_port.unwrap_or(DEFAULT_CAS_IROH_PORT)`).
///
/// Returns `Ok(None)` when no remote `iroh://` peers with direct IPv4 addresses are declared.
pub fn build_iroh_client_for_manifest(
    manifest: &FleetCasPeerManifest,
    local_host: &str,
) -> Result<Option<Arc<CasIrohClient>>, CasServerError> {
    let resolved = resolve_iroh_peer_endpoints(manifest, local_host)?;
    if resolved.is_empty() {
        return Ok(None);
    }
    let client = CasIrohClient::with_default_timeout()?;
    for (endpoint_id, addr) in resolved {
        client.register_peer(endpoint_id, SocketAddr::V4(addr))?;
    }
    Ok(Some(Arc::new(client)))
}

const OUTBOARDS_SUBDIR: &str = "outboards";

async fn handle_quic_connection(
    connection: quinn::Connection,
    store: CasDirectoryStore,
    metrics: Arc<CasMetrics>,
    signing_key: Arc<SigningKey>,
) {
    while let Ok((mut send, mut recv)) = connection.accept_bi().await {
        let stream_store = store.clone();
        let stream_metrics = Arc::clone(&metrics);
        let stream_signing_key = Arc::clone(&signing_key);
        tokio::spawn(async move {
            handle_quic_stream(&mut send, &mut recv, &stream_store, &stream_metrics, &stream_signing_key).await;
        });
    }
}

async fn handle_quic_stream(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    store: &CasDirectoryStore,
    metrics: &Arc<CasMetrics>,
    signing_key: &Arc<SigningKey>,
) {
    let (request_line, payload) = match read_framed_request(recv).await {
        Ok(parsed) => parsed,
        Err(CasServerError::Protocol(err)) => {
            let (status, body) = encode_error_response(&err);
            let _ = write_framed_response(send, status, &body).await;
            return;
        }
        Err(err) => {
            let (status, body) = encode_internal_error(&err.to_string());
            let _ = write_framed_response(send, status, &body).await;
            return;
        }
    };

    match parse_bao_request_line(&request_line) {
        Ok(Some(bao_request)) => {
            handle_bao_get_stream(send, &bao_request, &payload, store, metrics).await;
            return;
        }
        Err(err) => {
            let (status, body) = encode_error_response(&err);
            let _ = write_framed_response(send, status, &body).await;
            return;
        }
        Ok(None) => {}
    }

    let request = match parse_cas_request_line(&request_line) {
        Ok(req) => req,
        Err(err) => {
            let (status, body) = encode_error_response(&err);
            let _ = write_framed_response(send, status, &body).await;
            return;
        }
    };

    if matches!(request, CasRequest::ExecRustcAction) {
        let exec_store = store.clone();
        let exec_metrics = Arc::clone(metrics);
        let exec_signing_key = Arc::clone(signing_key);
        let (status, body) = match tokio::task::spawn_blocking(move || {
            handle_exec_rustc_action(&payload, &exec_store, &exec_metrics, &exec_signing_key)
        })
        .await
        {
            Ok(resp) => resp,
            Err(err) => encode_internal_error(&format!("remote-exec-worker-join:{err}")),
        };
        let _ = write_framed_response(send, status, &body).await;
        return;
    }

    let (status, body) = process_legacy_quic_request_parsed(request, &payload, store, metrics);
    let _ = write_framed_response(send, status, &body).await;
}

async fn handle_bao_get_stream(
    send: &mut quinn::SendStream,
    request: &BaoGetRequest,
    payload: &[u8],
    store: &CasDirectoryStore,
    metrics: &CasMetrics,
) {
    if !payload.is_empty() {
        let (status, body) =
            encode_error_response(&CasHttpError::MalformedRequest("bao-get-unexpected-request-body".to_string()));
        let _ = write_framed_response(send, status, &body).await;
        return;
    }

    let bytes = match store.get(&request.object_id) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            metrics.record_miss();
            let (status, body) = encode_error_response(&CasHttpError::NotFound(request.object_id.to_string()));
            let _ = write_framed_response(send, status, &body).await;
            return;
        }
        Err(CasServerError::Protocol(err)) => {
            if matches!(err, CasHttpError::DigestMismatch { .. }) {
                metrics.record_blake3_rejection();
            }
            let (status, body) = encode_error_response(&err);
            let _ = write_framed_response(send, status, &body).await;
            return;
        }
        Err(err) => {
            let (status, body) = encode_internal_error(&err.to_string());
            let _ = write_framed_response(send, status, &body).await;
            return;
        }
    };

    let total_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if let Err(err) = request.range.validate_for_len(total_len) {
        let (status, body) = encode_error_response(&CasHttpError::MalformedRequest(err.to_string()));
        let _ = write_framed_response(send, status, &body).await;
        return;
    }

    let outboard = match load_or_compute_bao_outboard(store, &request.object_id, &bytes) {
        Ok(ob) => ob,
        Err(err) => {
            let (status, body) = encode_internal_error(&err.to_string());
            let _ = write_framed_response(send, status, &body).await;
            return;
        }
    };

    let mut encoder = match BaoStreamEncoder::new(&bytes, &outboard, request.range) {
        Ok(enc) => enc,
        Err(err) => {
            let (status, body) = encode_error_response(&CasHttpError::MalformedRequest(err.to_string()));
            let _ = write_framed_response(send, status, &body).await;
            return;
        }
    };

    if send.write_all(&200_u16.to_be_bytes()).await.is_err() {
        return;
    }
    if send.write_all(&encoder.total_len().to_be_bytes()).await.is_err() {
        return;
    }

    let mut leaf_bytes_sent = 0_u64;
    loop {
        match encoder.next_frame() {
            Ok(Some(BaoEncodedFrame::Parent(pair))) => {
                if send.write_all(&pair).await.is_err() {
                    return;
                }
            }
            Ok(Some(BaoEncodedFrame::Leaf(chunk_bytes))) => {
                if !chunk_bytes.is_empty() && send.write_all(chunk_bytes).await.is_err() {
                    return;
                }
                leaf_bytes_sent = leaf_bytes_sent.saturating_add(u64::try_from(chunk_bytes.len()).unwrap_or(0));
            }
            Ok(None) => break,
            Err(_) => {
                let _ = send.reset(1u32.into());
                return;
            }
        }
    }

    if send.finish().is_ok() {
        metrics.record_local_hit(leaf_bytes_sent);
    }
}

fn process_legacy_quic_request_parsed(
    request: CasRequest,
    payload: &[u8],
    store: &CasDirectoryStore,
    metrics: &CasMetrics,
) -> (u16, Vec<u8>) {
    match request {
        CasRequest::Health => {
            let health = CasHealthStatus::from_snapshot(metrics.snapshot(), CasTransportMode::IrohOnly);
            let body = serde_json::to_vec(&health).unwrap_or_default();
            (200, body)
        }
        CasRequest::Metrics => {
            let body = metrics.snapshot().render_prometheus().into_bytes();
            (200, body)
        }
        CasRequest::GetObject(id) => match store.get(&id) {
            Ok(Some(bytes)) => {
                metrics.record_local_hit(bytes.len() as u64);
                (200, bytes)
            }
            Ok(None) => {
                metrics.record_miss();
                encode_error_response(&CasHttpError::NotFound(id.to_string()))
            }
            Err(CasServerError::Protocol(err)) => {
                if matches!(err, CasHttpError::DigestMismatch { .. }) {
                    metrics.record_blake3_rejection();
                }
                encode_error_response(&err)
            }
            Err(err) => encode_internal_error(&err.to_string()),
        },
        CasRequest::PutObject(id) => {
            if let Err(err) = validate_payload_size(payload.len()) {
                return encode_error_response(&err);
            }
            match store.put(&id, payload) {
                Ok(()) => {
                    if let Ok(outboard) = BaoOutboard::compute(payload) {
                        let _ = persist_bao_outboard(store, &id, &outboard);
                    }
                    let body = serde_json::to_vec(&StoredBody {
                        status: "stored",
                        id: id.to_string(),
                        bytes: payload.len(),
                    })
                    .unwrap_or_default();
                    (200, body)
                }
                Err(CasServerError::Protocol(err)) => {
                    if matches!(err, CasHttpError::DigestMismatch { .. }) {
                        metrics.record_blake3_rejection();
                    }
                    encode_error_response(&err)
                }
                Err(err) => encode_internal_error(&err.to_string()),
            }
        }
        CasRequest::GetSharedRust(route) => match store.get_shared_rust(&route) {
            Ok(Some(bytes)) => {
                metrics.record_local_hit(bytes.len() as u64);
                (200, bytes)
            }
            Ok(None) => {
                metrics.record_miss();
                encode_error_response(&CasHttpError::NotFound(route.canonical_path()))
            }
            Err(CasServerError::Protocol(err)) => {
                if matches!(err, CasHttpError::DigestMismatch { .. }) {
                    metrics.record_blake3_rejection();
                }
                encode_error_response(&err)
            }
            Err(err) => encode_internal_error(&err.to_string()),
        },
        CasRequest::PutSharedRust(route) => {
            if let Err(err) = validate_payload_size(payload.len()) {
                return encode_error_response(&err);
            }
            match store.put_shared_rust(&route, payload, false) {
                Ok(()) => {
                    let body = serde_json::to_vec(&StoredBody {
                        status: "stored",
                        id: route.canonical_path(),
                        bytes: payload.len(),
                    })
                    .unwrap_or_default();
                    (200, body)
                }
                Err(CasServerError::Protocol(err)) => {
                    if matches!(err, CasHttpError::DigestMismatch { .. }) {
                        metrics.record_blake3_rejection();
                    }
                    encode_error_response(&err)
                }
                Err(err) => encode_internal_error(&err.to_string()),
            }
        }
        CasRequest::GetKeyed { namespace, key } => match store.get_keyed(namespace, &key) {
            Ok(Some(bytes)) => {
                metrics.record_local_hit(bytes.len() as u64);
                (200, bytes)
            }
            Ok(None) => {
                metrics.record_miss();
                encode_error_response(&CasHttpError::NotFound(namespace.canonical_path(&key)))
            }
            Err(CasServerError::Protocol(err)) => encode_error_response(&err),
            Err(err) => encode_internal_error(&err.to_string()),
        },
        CasRequest::PutKeyed { namespace, key } => {
            if let Err(err) = validate_payload_size(payload.len()) {
                return encode_error_response(&err);
            }
            match store.put_keyed(namespace, &key, payload) {
                Ok(()) => {
                    let body = serde_json::to_vec(&StoredBody {
                        status: "stored",
                        id: namespace.canonical_path(&key),
                        bytes: payload.len(),
                    })
                    .unwrap_or_default();
                    (200, body)
                }
                Err(CasServerError::Protocol(err)) => encode_error_response(&err),
                Err(err) => encode_internal_error(&err.to_string()),
            }
        }
        CasRequest::ExecRustcAction => {
            encode_error_response(&CasHttpError::MalformedRequest("exec-rustc-must-dispatch-async".to_string()))
        }
    }
}

const MAX_REMOTE_EXEC_WIRE_JSON_BYTES: usize = (MAX_INLINE_QUIC_PAYLOAD_BYTES * 2) + 65_536;
const AR_ARCHIVE_MAGIC: &[u8; 8] = b"!<arch>\n";
const AR_CANONICAL_MTIME: &[u8; 12] = b"0           ";
const AR_CANONICAL_UID: &[u8; 6] = b"0     ";
const AR_CANONICAL_GID: &[u8; 6] = b"0     ";
const AR_CANONICAL_MODE: &[u8; 8] = b"100644  ";

#[derive(Debug, Clone)]
struct RemoteRustcToolchain {
    canonical_rustc: PathBuf,
    canonical_sysroot: PathBuf,
}

fn resolve_executable_in_path(bin: &str) -> Option<PathBuf> {
    let direct = Path::new(bin);
    let candidate = if direct.components().count() > 1 {
        direct.is_file().then(|| direct.to_path_buf())
    } else {
        std::env::var_os("PATH").and_then(|path_var| {
            std::env::split_paths(&path_var).map(|dir| dir.join(bin)).find(|candidate| candidate.is_file())
        })
    }?;
    Some(fs::canonicalize(&candidate).unwrap_or(candidate))
}

fn resolve_remote_rustc_toolchain() -> Result<RemoteRustcToolchain, String> {
    type CacheKey = (String, u64, u64, u32, String);
    static TOOLCHAIN_CACHE: OnceLock<Mutex<BTreeMap<CacheKey, RemoteRustcToolchain>>> = OnceLock::new();

    let rustc_bin = "rustc";
    let resolved_input = resolve_executable_in_path(rustc_bin);
    let rustup_tc = std::env::var("RUSTUP_TOOLCHAIN").unwrap_or_default();
    let cache_key = if let Some(ref canon) = resolved_input
        && let Ok(meta) = fs::metadata(canon)
    {
        let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        (
            canon.to_string_lossy().into_owned(),
            meta.len(),
            modified.map_or(0, |d| d.as_secs()),
            modified.map_or(0, |d| d.subsec_nanos()),
            rustup_tc,
        )
    } else {
        (rustc_bin.to_string(), 0, 0, 0, rustup_tc)
    };

    let map = TOOLCHAIN_CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Ok(guard) = map.lock()
        && let Some(cached) = guard.get(&cache_key)
    {
        return Ok(cached.clone());
    }

    let sysroot_out = Command::new(rustc_bin)
        .args(["--print", "sysroot"])
        .output()
        .map_err(|err| format!("running `rustc --print sysroot`: {err}"))?;
    if !sysroot_out.status.success() {
        let stderr = String::from_utf8_lossy(&sysroot_out.stderr);
        return Err(format!("`rustc --print sysroot` failed: {}", stderr.trim()));
    }
    let sysroot_str = String::from_utf8_lossy(&sysroot_out.stdout).trim().to_string();
    if sysroot_str.is_empty() {
        return Err("`rustc --print sysroot` returned empty output".to_string());
    }
    let sysroot_raw = PathBuf::from(&sysroot_str);
    let canonical_sysroot = fs::canonicalize(&sysroot_raw).unwrap_or(sysroot_raw);
    let sysroot_rustc_candidate = canonical_sysroot.join("bin").join("rustc");
    let canonical_rustc = if sysroot_rustc_candidate.is_file() {
        fs::canonicalize(&sysroot_rustc_candidate).unwrap_or(sysroot_rustc_candidate)
    } else if let Some(ref resolved) = resolved_input {
        resolved.clone()
    } else {
        PathBuf::from(rustc_bin)
    };

    let resolved = RemoteRustcToolchain {
        canonical_rustc,
        canonical_sysroot,
    };
    if let Ok(mut guard) = map.lock() {
        guard.insert(cache_key, resolved.clone());
    }
    Ok(resolved)
}

fn canonicalize_remote_ar_in_place(bytes: &mut [u8]) -> Result<bool, String> {
    if !bytes.starts_with(AR_ARCHIVE_MAGIC) {
        return Ok(false);
    }
    let archive_len = bytes.len();
    let mut offset = AR_MAGIC_LEN;
    let mut normalized_any = false;
    let mut malformed_seen = false;

    while offset < archive_len {
        let Some(header_end) = offset.checked_add(AR_HEADER_LEN) else {
            malformed_seen = true;
            break;
        };
        if header_end > archive_len {
            malformed_seen = true;
            break;
        }
        if &bytes[offset + 58..offset + 60] != b"`\n" {
            malformed_seen = true;
            break;
        }
        let Some(member_size) = std::str::from_utf8(&bytes[offset + 48..offset + 58])
            .ok()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .and_then(|text| text.parse::<usize>().ok())
        else {
            malformed_seen = true;
            break;
        };
        let Some(next_offset) = validate_ar_member_span(archive_len, offset, member_size) else {
            malformed_seen = true;
            break;
        };
        bytes[offset + 16..offset + 28].copy_from_slice(AR_CANONICAL_MTIME);
        bytes[offset + 28..offset + 34].copy_from_slice(AR_CANONICAL_UID);
        bytes[offset + 34..offset + 40].copy_from_slice(AR_CANONICAL_GID);
        bytes[offset + 40..offset + 48].copy_from_slice(AR_CANONICAL_MODE);
        normalized_any = true;
        offset = next_offset;
    }

    if !validate_ar_exhausted(offset, archive_len, malformed_seen) {
        return Err("malformed or truncated GNU ar archive rejected".to_string());
    }
    Ok(normalized_any)
}

#[cfg(target_os = "linux")]
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
#[cfg(target_os = "linux")]
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
#[cfg(target_os = "linux")]
const LANDLOCK_ABI_V1_ALL_FS: u64 = 0x1FFF;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_FS_REFER: u64 = 1_u64 << 13;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_RO_EXEC: u64 = 0x000D;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_FILE_ONLY_MASK: u64 = 0x0007;

#[cfg(target_os = "linux")]
#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

#[cfg(target_os = "linux")]
fn remote_landlock_handled_fs_mask() -> Option<u64> {
    static LANDLOCK_MASK: OnceLock<Option<u64>> = OnceLock::new();
    *LANDLOCK_MASK.get_or_init(|| {
        // SAFETY: Querying Landlock ABI version with NULL attr and size 0 is read-only.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<LandlockRulesetAttr>(),
                0_usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        let abi = i32::try_from(rc).ok().filter(|version| *version > 0)?;
        Some(if abi >= 2 {
            LANDLOCK_ABI_V1_ALL_FS | LANDLOCK_ACCESS_FS_REFER
        } else {
            LANDLOCK_ABI_V1_ALL_FS
        })
    })
}

#[cfg(not(target_os = "linux"))]
const fn remote_landlock_handled_fs_mask() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
struct PreparedRemoteLandlockRules {
    handled_access_fs: u64,
    entries: Vec<(fs::File, u64)>,
}

#[cfg(target_os = "linux")]
fn add_remote_landlock_path(map: &mut BTreeMap<PathBuf, u64>, path: &Path, access: u64) {
    let candidates = [
        Some(path.to_path_buf()),
        fs::canonicalize(path).ok().filter(|canon| canon != path),
    ];
    for candidate in candidates.into_iter().flatten() {
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        let effective = if meta.is_dir() {
            access
        } else {
            access & LANDLOCK_ACCESS_FILE_ONLY_MASK
        };
        if effective != 0 {
            *map.entry(candidate).or_insert(0) |= effective;
        }
    }
}

#[cfg(target_os = "linux")]
fn prepare_remote_sandbox_rules(
    src_root: &Path,
    out_root: &Path,
    stage_root: &Path,
    toolchain: &RemoteRustcToolchain,
) -> Result<PreparedRemoteLandlockRules, String> {
    use std::os::unix::fs::OpenOptionsExt;

    let handled_access_fs =
        remote_landlock_handled_fs_mask().ok_or_else(|| "remote Landlock ABI unavailable".to_string())?;
    let mut allowlist: BTreeMap<PathBuf, u64> = BTreeMap::new();

    for sys_path in ["/nix/store", "/lib", "/lib64", "/usr", "/run/current-system/sw", "/dev"] {
        add_remote_landlock_path(&mut allowlist, Path::new(sys_path), LANDLOCK_ACCESS_RO_EXEC);
    }
    add_remote_landlock_path(&mut allowlist, &toolchain.canonical_sysroot, LANDLOCK_ACCESS_RO_EXEC);
    if let Some(bin_dir) = toolchain.canonical_rustc.parent() {
        add_remote_landlock_path(&mut allowlist, bin_dir, LANDLOCK_ACCESS_RO_EXEC);
        if let Some(tc_root) = bin_dir.parent() {
            add_remote_landlock_path(&mut allowlist, tc_root, LANDLOCK_ACCESS_RO_EXEC);
        }
    }
    add_remote_landlock_path(&mut allowlist, src_root, LANDLOCK_ACCESS_RO_EXEC);
    add_remote_landlock_path(&mut allowlist, out_root, handled_access_fs);
    add_remote_landlock_path(&mut allowlist, stage_root, handled_access_fs);
    add_remote_landlock_path(&mut allowlist, Path::new("/dev/null"), LANDLOCK_ABI_V1_ALL_FS);

    let mut guard = PreparedRemoteLandlockRules {
        handled_access_fs,
        entries: Vec::with_capacity(allowlist.len()),
    };

    for (path, allowed_access) in allowlist {
        if let Ok(file) = fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_CLOEXEC).open(&path) {
            guard.entries.push((file, allowed_access));
        }
    }

    if guard.entries.is_empty() {
        return Err("remote Landlock sandbox setup produced zero allowlist file descriptors".to_string());
    }

    Ok(guard)
}

#[cfg(target_os = "linux")]
fn install_remote_sandbox_pre_exec(cmd: &mut Command, prepared: &PreparedRemoteLandlockRules) {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let handled_access_fs = prepared.handled_access_fs;
    let child_rules: Vec<(i32, u64)> =
        prepared.entries.iter().map(|(file, access)| (file.as_raw_fd(), *access)).collect();
    // SAFETY: Every path FD was pre-opened in the parent before `fork()`. Inside `pre_exec`,
    // only async-signal-safe syscalls (`unshare`, `prctl`, `syscall`, `open`, `close`) run on
    // pre-allocated slice data with zero heap allocations and zero locks.
    unsafe {
        cmd.pre_exec(move || {
            if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }

            let attr = LandlockRulesetAttr { handled_access_fs };
            let ruleset_raw = libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr,
                std::mem::size_of::<LandlockRulesetAttr>(),
                0_u32,
            );
            let ruleset_fd = match i32::try_from(ruleset_raw) {
                Ok(fd) if fd >= 0 => fd,
                _ => return Err(io::Error::last_os_error()),
            };

            let mut failed: Option<io::Error> = None;

            for &(parent_fd, allowed_access) in &child_rules {
                let rule = LandlockPathBeneathAttr {
                    allowed_access,
                    parent_fd,
                };
                let rc =
                    libc::syscall(libc::SYS_landlock_add_rule, ruleset_fd, LANDLOCK_RULE_PATH_BENEATH, &rule, 0_u32);
                if rc != 0 {
                    failed = Some(io::Error::last_os_error());
                    break;
                }
            }

            if failed.is_none() {
                let proc_self_fd = libc::open(c"/proc/self".as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
                if proc_self_fd >= 0 {
                    let rule = LandlockPathBeneathAttr {
                        allowed_access: LANDLOCK_ACCESS_RO_EXEC,
                        parent_fd: proc_self_fd,
                    };
                    let rc = libc::syscall(
                        libc::SYS_landlock_add_rule,
                        ruleset_fd,
                        LANDLOCK_RULE_PATH_BENEATH,
                        &rule,
                        0_u32,
                    );
                    libc::close(proc_self_fd);
                    if rc != 0 {
                        failed = Some(io::Error::last_os_error());
                    }
                }
            }

            if failed.is_none() {
                let restrict_rc = libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0_u32);
                if restrict_rc != 0 {
                    failed = Some(io::Error::last_os_error());
                }
            }

            libc::close(ruleset_fd);
            for &(parent_fd, _) in &child_rules {
                libc::close(parent_fd);
            }

            match failed {
                Some(err) => Err(err),
                None => Ok(()),
            }
        });
    }
}

fn handle_exec_rustc_action(
    payload: &[u8],
    store: &CasDirectoryStore,
    metrics: &CasMetrics,
    signing_key: &SigningKey,
) -> (u16, Vec<u8>) {
    let started = Instant::now();

    if payload.len() > MAX_REMOTE_EXEC_WIRE_JSON_BYTES {
        return encode_error_response(&CasHttpError::PayloadTooLarge {
            size: payload.len(),
            max: MAX_REMOTE_EXEC_WIRE_JSON_BYTES,
        });
    }

    let req: RemoteRustcRequest = match serde_json::from_slice(payload) {
        Ok(parsed) => parsed,
        Err(err) => {
            return encode_error_response(&CasHttpError::MalformedRequest(format!("invalid-exec-rustc-json:{err}")));
        }
    };

    let validated = match req.validate_and_decode() {
        Ok(v) => v,
        Err(err) => return encode_error_response(&err),
    };

    let landlock_active = remote_landlock_handled_fs_mask().is_some();
    let net_ns_isolated = cfg!(target_os = "linux");
    let pre_admission = decide_sandbox_admission(SandboxFacts {
        landlock_active,
        net_ns_isolated,
        env_cleared: true,
        undeclared_read_blocked: false,
        net_attempt_detected: false,
        require_strict_sandbox: true,
    });
    if pre_admission == SandboxDecision::RejectNonHermetic {
        return encode_error_response(&CasHttpError::TransportPolicyRejected(
            "remote-exec-requires-linux-landlock-netns-sandbox".to_string(),
        ));
    }

    let mut resolved_deps: Vec<(String, String, Vec<u8>)> = Vec::with_capacity(validated.dep_rlibs.len());
    for (extern_name, rlib_name, obj_id) in &validated.dep_rlibs {
        let bytes = match store.get(obj_id) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                metrics.record_miss();
                return encode_error_response(&CasHttpError::NotFound(format!("missing-dep-rlib:{obj_id}")));
            }
            Err(CasServerError::Protocol(err)) => {
                if matches!(err, CasHttpError::DigestMismatch { .. }) {
                    metrics.record_blake3_rejection();
                }
                return encode_error_response(&err);
            }
            Err(err) => return encode_internal_error(&err.to_string()),
        };
        if let Err(err) = verify_object_digest(obj_id, &bytes) {
            metrics.record_blake3_rejection();
            return encode_error_response(&err);
        }
        resolved_deps.push((extern_name.as_str().to_string(), rlib_name.clone(), bytes));
    }
    resolved_deps.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let toolchain = match resolve_remote_rustc_toolchain() {
        Ok(tc) => tc,
        Err(err) => return encode_internal_error(&err),
    };

    let temp_dir = match tempfile::Builder::new().prefix("mantle-remote-rustc-").tempdir() {
        Ok(dir) => dir,
        Err(err) => return encode_internal_error(&format!("create-remote-rustc-tempdir:{err}")),
    };
    let root = fs::canonicalize(temp_dir.path()).unwrap_or_else(|_| temp_dir.path().to_path_buf());
    let src_root = root.join("src");
    let out_root = root.join("out");
    let stage_root = root.join("stage");
    if let Err(err) = fs::create_dir_all(&src_root)
        .and_then(|()| fs::create_dir_all(&out_root))
        .and_then(|()| fs::create_dir_all(&stage_root))
    {
        return encode_internal_error(&format!("create-remote-rustc-dirs:{err}"));
    }

    for (rel_path, bytes) in &validated.source_files {
        let dst = src_root.join(rel_path);
        if let Some(parent) = dst.parent()
            && let Err(err) = fs::create_dir_all(parent)
        {
            return encode_internal_error(&format!("create-remote-src-dir:{err}"));
        }
        if let Err(err) = fs::write(&dst, bytes) {
            return encode_internal_error(&format!("write-remote-src:{err}"));
        }
    }

    for (_extern_name, rlib_name, bytes) in &resolved_deps {
        let dst = out_root.join(rlib_name);
        if let Err(err) = fs::write(&dst, bytes) {
            return encode_internal_error(&format!("write-remote-dep:{err}"));
        }
    }

    let tmp_out = if req.is_lib {
        stage_root.join(format!("lib{}.rlib", validated.crate_name))
    } else {
        stage_root.join(validated.crate_name.as_str())
    };
    let path_env = match toolchain.canonical_rustc.parent() {
        Some(parent) => format!("{}:/run/current-system/sw/bin", parent.display()),
        None => "/run/current-system/sw/bin".to_string(),
    };

    let mut cmd = Command::new(&toolchain.canonical_rustc);
    cmd.env_clear();
    cmd.env("SOURCE_DATE_EPOCH", "1");
    cmd.env("LC_ALL", "C");
    cmd.env("TZ", "UTC");
    cmd.env("ZERO_AR_DATE", "1");
    cmd.env("TMPDIR", &stage_root);
    cmd.env("PATH", &path_env);
    cmd.current_dir(&src_root);

    cmd.arg("--crate-type")
        .arg(if req.is_lib { "rlib" } else { "bin" })
        .arg("--crate-name")
        .arg(validated.crate_name.as_str())
        .arg("--edition")
        .arg(&req.edition)
        .arg("-C")
        .arg("opt-level=3")
        .arg("-C")
        .arg("symbol-mangling-version=v0")
        .arg("-C")
        .arg(format!("metadata={}", req.metadata_tag))
        .arg("-C")
        .arg("codegen-units=1")
        .arg("-C")
        .arg("debuginfo=0")
        .arg(format!("--remap-path-prefix={}=/mantle-src", src_root.display()))
        .arg(format!("--remap-path-prefix={}=/mantle-out", out_root.display()))
        .arg(format!("--remap-path-prefix={}=/mantle-stage", stage_root.display()))
        .arg(format!("--remap-path-prefix={}=/mantle-sysroot", toolchain.canonical_sysroot.display()))
        .arg("-L")
        .arg(format!("dependency={}", out_root.display()));

    if !req.is_lib
        && let Some(canon_cc) = resolve_executable_in_path("cc")
    {
        cmd.arg("-C").arg(format!("linker={}", canon_cc.display()));
    }

    for (extern_name, rlib_name, _bytes) in &resolved_deps {
        let dep_rlib = out_root.join(rlib_name);
        cmd.arg("--extern").arg(format!("{extern_name}={}", dep_rlib.display()));
    }

    let tmp_dep = stage_root.join(format!("{}.d", validated.crate_name));
    cmd.arg("--out-dir").arg(&stage_root);
    cmd.arg(format!("--emit=dep-info={},link={}", tmp_dep.display(), tmp_out.display()));
    cmd.arg(&req.entry_rel_path);

    #[cfg(target_os = "linux")]
    let sandbox_guard = match prepare_remote_sandbox_rules(&src_root, &out_root, &stage_root, &toolchain) {
        Ok(prepared) => {
            install_remote_sandbox_pre_exec(&mut cmd, &prepared);
            prepared
        }
        Err(err) => return encode_internal_error(&err),
    };

    let output = match cmd.output() {
        Ok(out) => out,
        Err(err) => {
            #[cfg(target_os = "linux")]
            drop(sandbox_guard);
            return encode_internal_error(&format!("spawn-remote-rustc:{err}"));
        }
    };
    #[cfg(target_os = "linux")]
    drop(sandbox_guard);

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr_lower = stderr.to_ascii_lowercase();
    let undeclared_read_blocked = stderr_lower.contains("permission denied")
        || stderr_lower.contains("os error 13")
        || stderr_lower.contains("eacces");
    let net_attempt_detected = stderr_lower.contains("network is unreachable")
        || stderr_lower.contains("enetunreach")
        || stderr_lower.contains("os error 101")
        || stderr_lower.contains("address not available")
        || stderr_lower.contains("eaddrnotavail");
    let post_admission = decide_sandbox_admission(SandboxFacts {
        landlock_active,
        net_ns_isolated,
        env_cleared: true,
        undeclared_read_blocked,
        net_attempt_detected,
        require_strict_sandbox: true,
    });

    if !output.status.success() {
        if post_admission == SandboxDecision::RejectNonHermetic {
            return encode_error_response(&CasHttpError::TransportPolicyRejected(format!(
                "remote-exec-non-hermetic:{}",
                stderr.trim()
            )));
        }
        return encode_error_response(&CasHttpError::MalformedRequest(format!(
            "remote-rustc-failed:{}",
            stderr.trim()
        )));
    }
    if post_admission == SandboxDecision::RejectNonHermetic {
        return encode_error_response(&CasHttpError::TransportPolicyRejected(format!(
            "remote-exec-post-sandbox-rejected:{}",
            stderr.trim()
        )));
    }

    let mut artifact_bytes = match fs::read(&tmp_out) {
        Ok(bytes) => bytes,
        Err(err) => return encode_internal_error(&format!("read-remote-rustc-output:{err}")),
    };
    if let Err(err) = validate_payload_size(artifact_bytes.len()) {
        return encode_error_response(&err);
    }
    if req.is_lib && !artifact_bytes.starts_with(AR_ARCHIVE_MAGIC) {
        return encode_internal_error("malformed or truncated GNU ar archive rejected");
    }
    if let Err(err) = canonicalize_remote_ar_in_place(&mut artifact_bytes) {
        return encode_internal_error(&err);
    }

    let artifact_id = CasObjectId::from_bytes(&artifact_bytes);
    if let Err(err) = store.put(&artifact_id, &artifact_bytes) {
        return encode_internal_error(&format!("store-remote-rustc-artifact:{err}"));
    }
    if let Ok(outboard) = BaoOutboard::compute(&artifact_bytes) {
        let _ = persist_bao_outboard(store, &artifact_id, &outboard);
    }

    let peer_node_id = format_endpoint_id_hex(&signing_key.verifying_key().to_bytes());
    let attest_msg =
        remote_exec_attestation_message(validated.crate_name.as_str(), artifact_id.as_str(), &peer_node_id);
    let signature = signing_key.sign(attest_msg.as_bytes());
    let ed25519_sig_hex = data_encoding::HEXLOWER.encode(&signature.to_bytes());
    let artifact_bytes_hex = data_encoding::HEXLOWER.encode(&artifact_bytes);
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    let response = RemoteRustcResponse {
        status: "ok".to_string(),
        crate_name: validated.crate_name.as_str().to_string(),
        artifact_blake3: artifact_id.to_string(),
        peer_node_id,
        ed25519_sig_hex,
        artifact_bytes_hex,
        elapsed_ms,
    };
    let resp_body = match serde_json::to_vec(&response) {
        Ok(body) => body,
        Err(err) => return encode_internal_error(&format!("serialize-remote-rustc-response:{err}")),
    };
    if let Err(err) = validate_payload_size(resp_body.len()) {
        return encode_error_response(&err);
    }
    metrics.record_local_hit(artifact_bytes.len() as u64);
    (200, resp_body)
}

fn bao_outboard_path(store: &CasDirectoryStore, id: &CasObjectId) -> PathBuf {
    store.root().join(OUTBOARDS_SUBDIR).join(id.shard_prefix()).join(format!("{}.bao", id.as_str()))
}

fn persist_bao_outboard(
    store: &CasDirectoryStore,
    id: &CasObjectId,
    outboard: &BaoOutboard,
) -> Result<(), CasServerError> {
    let target_path = bao_outboard_path(store, id);
    let Some(shard_dir) = target_path.parent() else {
        return Ok(());
    };
    fs::create_dir_all(shard_dir).map_err(|source| CasServerError::Io {
        context: format!("create-cas-outboard-dir:{}", shard_dir.display()),
        source,
    })?;
    let mut temp = NamedTempFile::new_in(shard_dir).map_err(|source| CasServerError::Io {
        context: format!("create-cas-outboard-temp:{}", shard_dir.display()),
        source,
    })?;
    temp.write_all(outboard.as_bytes()).map_err(|source| CasServerError::Io {
        context: format!("write-cas-outboard-temp:{}", target_path.display()),
        source,
    })?;
    temp.as_file().sync_all().map_err(|source| CasServerError::Io {
        context: format!("sync-cas-outboard-temp:{}", target_path.display()),
        source,
    })?;
    temp.persist(&target_path).map_err(|error| CasServerError::Io {
        context: format!("persist-cas-outboard:{}", target_path.display()),
        source: error.error,
    })?;
    Ok(())
}

fn load_or_compute_bao_outboard(
    store: &CasDirectoryStore,
    id: &CasObjectId,
    bytes: &[u8],
) -> Result<BaoOutboard, CasServerError> {
    let total_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let expected_len = expected_outboard_bytes(total_len);
    let path = bao_outboard_path(store, id);
    if let Ok(raw) = fs::read(&path)
        && u64::try_from(raw.len()).unwrap_or(u64::MAX) == expected_len
        && let Ok(root) = parse_object_id_hash(id)
        && let Ok(outboard) = BaoOutboard::from_parts(root, total_len, raw)
    {
        return Ok(outboard);
    }

    let outboard = BaoOutboard::compute(bytes).map_err(map_bao_error)?;
    let _ = persist_bao_outboard(store, id, &outboard);
    Ok(outboard)
}

async fn read_bao_verified_response<F>(
    recv: &mut quinn::RecvStream,
    expected_root: blake3::Hash,
    chunk_range: BaoChunkRange,
    on_chunk: &mut F,
) -> Result<Option<u64>, CasServerError>
where
    F: FnMut(BaoVerifiedChunk) -> Result<(), BaoStreamError>,
{
    let mut status_buf = [0_u8; 2];
    recv.read_exact(&mut status_buf).await.map_err(|err| quic_read_err("read-iroh-bao-status", err))?;
    let status = u16::from_be_bytes(status_buf);

    if status != 200 {
        let mut body_len_buf = [0_u8; 8];
        recv.read_exact(&mut body_len_buf)
            .await
            .map_err(|err| quic_read_err("read-iroh-bao-err-len", err))?;
        let body_len = usize::try_from(u64::from_be_bytes(body_len_buf)).map_err(|_| {
            CasServerError::Protocol(CasHttpError::PayloadTooLarge {
                size: usize::MAX,
                max: MAX_CAS_OBJECT_BYTES,
            })
        })?;
        validate_payload_size(body_len)?;
        let mut body = vec![0_u8; body_len];
        if body_len > 0 {
            recv.read_exact(&mut body).await.map_err(|err| quic_read_err("read-iroh-bao-err-body", err))?;
        }
        if status == 404 {
            return Ok(None);
        }
        return Err(map_error_status(status, &body));
    }

    let mut total_len_buf = [0_u8; 8];
    recv.read_exact(&mut total_len_buf)
        .await
        .map_err(|err| quic_read_err("read-iroh-bao-total-len", err))?;
    let total_len = u64::from_be_bytes(total_len_buf);

    let mut decoder = BaoStreamDecoder::new(expected_root, total_len, chunk_range).map_err(map_bao_error)?;
    let mut frame_buf = Vec::with_capacity(usize::try_from(BAO_CHUNK_GROUP_BYTES).unwrap_or(16_384));

    while let Some(frame_len) = decoder.next_frame_len() {
        let frame_usize = usize::try_from(frame_len).map_err(|_| {
            CasServerError::Protocol(CasHttpError::PayloadTooLarge {
                size: usize::MAX,
                max: MAX_CAS_OBJECT_BYTES,
            })
        })?;
        frame_buf.resize(frame_usize, 0);
        if frame_usize > 0 {
            recv.read_exact(&mut frame_buf).await.map_err(|err| quic_read_err("read-iroh-bao-frame", err))?;
        }
        if let Some(chunk) = decoder.verify_next_frame(&frame_buf).map_err(map_bao_error)? {
            on_chunk(chunk).map_err(map_bao_error)?;
        }
    }

    let mut trailing = [0_u8; 1];
    match recv.read(&mut trailing).await {
        Ok(None) => Ok(Some(total_len)),
        Ok(Some(extra)) => Err(map_bao_error(BaoStreamError::TrailingBytes {
            count: u64::try_from(extra).unwrap_or(1),
        })),
        Err(err) => Err(CasServerError::Io {
            context: "read-iroh-bao-eof".to_string(),
            source: std::io::Error::other(err.to_string()),
        }),
    }
}

fn map_bao_error(err: BaoStreamError) -> CasServerError {
    match err {
        BaoStreamError::RootMismatch { expected, actual } => {
            CasServerError::Protocol(CasHttpError::DigestMismatch { expected, actual })
        }
        BaoStreamError::ParentHashMismatch { node_index } => CasServerError::Protocol(CasHttpError::DigestMismatch {
            expected: format!("bao-parent-node:{node_index}"),
            actual: "parent-hash-mismatch".to_string(),
        }),
        BaoStreamError::LeafHashMismatch {
            group_index,
            byte_offset,
        } => CasServerError::Protocol(CasHttpError::DigestMismatch {
            expected: format!("bao-leaf-group:{group_index}:offset:{byte_offset}"),
            actual: "leaf-hash-mismatch".to_string(),
        }),
        BaoStreamError::PayloadTooLarge { size, max } => CasServerError::Protocol(CasHttpError::PayloadTooLarge {
            size: usize::try_from(size).unwrap_or(usize::MAX),
            max: usize::try_from(max).unwrap_or(MAX_CAS_OBJECT_BYTES),
        }),
        BaoStreamError::TruncatedStream { detail } => CasServerError::Io {
            context: format!("bao-stream-truncated:{detail}"),
            source: std::io::Error::new(std::io::ErrorKind::UnexpectedEof, detail),
        },
        BaoStreamError::InvalidRange { .. }
        | BaoStreamError::RangeOutOfBounds { .. }
        | BaoStreamError::OutboardLengthMismatch { .. }
        | BaoStreamError::DataLengthMismatch { .. }
        | BaoStreamError::UnexpectedFrameSize { .. }
        | BaoStreamError::DecoderStateError(_)
        | BaoStreamError::TrailingBytes { .. }
        | BaoStreamError::EncodeFailed(_)
        | BaoStreamError::MalformedRequest(_)
        | BaoStreamError::IncompleteReassembly { .. } => {
            CasServerError::Protocol(CasHttpError::MalformedRequest(err.to_string()))
        }
    }
}

fn encode_error_response(error: &CasHttpError) -> (u16, Vec<u8>) {
    let body = serde_json::to_vec(&ErrorBody {
        error: error.error_code().to_string(),
        detail: error.to_string(),
    })
    .unwrap_or_default();
    (error.status_code(), body)
}

fn encode_internal_error(detail: &str) -> (u16, Vec<u8>) {
    let body = serde_json::to_vec(&ErrorBody {
        error: "internal-error".to_string(),
        detail: detail.to_string(),
    })
    .unwrap_or_default();
    (500, body)
}

async fn write_framed_request(
    send: &mut quinn::SendStream,
    request_line: &[u8],
    body: &[u8],
) -> Result<(), CasServerError> {
    let line_len = u32::try_from(request_line.len()).map_err(|_| {
        CasServerError::Protocol(CasHttpError::MalformedRequest("iroh-request-line-too-long".to_string()))
    })?;
    let body_len = u64::try_from(body.len()).map_err(|_| {
        CasServerError::Protocol(CasHttpError::PayloadTooLarge {
            size: body.len(),
            max: MAX_CAS_OBJECT_BYTES,
        })
    })?;

    send.write_all(&line_len.to_be_bytes())
        .await
        .map_err(|err| quic_write_err("write-iroh-req-line-len", err))?;
    send.write_all(request_line).await.map_err(|err| quic_write_err("write-iroh-req-line", err))?;
    send.write_all(&body_len.to_be_bytes())
        .await
        .map_err(|err| quic_write_err("write-iroh-req-body-len", err))?;
    if !body.is_empty() {
        send.write_all(body).await.map_err(|err| quic_write_err("write-iroh-req-body", err))?;
    }
    send.finish().map_err(|err| CasServerError::Io {
        context: "finish-iroh-req-stream".to_string(),
        source: std::io::Error::other(err.to_string()),
    })?;
    Ok(())
}

async fn read_framed_request(recv: &mut quinn::RecvStream) -> Result<(String, Vec<u8>), CasServerError> {
    let mut line_len_buf = [0_u8; 4];
    recv.read_exact(&mut line_len_buf)
        .await
        .map_err(|err| quic_read_err("read-iroh-req-line-len", err))?;
    let line_len = usize::try_from(u32::from_be_bytes(line_len_buf)).map_err(|_| {
        CasServerError::Protocol(CasHttpError::MalformedRequest("iroh-request-line-length-overflow".to_string()))
    })?;
    if line_len == 0 || line_len > MAX_HTTP_REQUEST_LINE_BYTES + 2 {
        return Err(CasServerError::Protocol(CasHttpError::MalformedRequest("iroh-request-line-length".to_string())));
    }

    let mut line_bytes = vec![0_u8; line_len];
    recv.read_exact(&mut line_bytes).await.map_err(|err| quic_read_err("read-iroh-req-line", err))?;
    let line_raw = String::from_utf8(line_bytes).map_err(|_| {
        CasServerError::Protocol(CasHttpError::MalformedRequest("iroh-request-line-non-utf8".to_string()))
    })?;
    let line = line_raw.trim_end_matches("\r\n").to_string();

    let mut body_len_buf = [0_u8; 8];
    recv.read_exact(&mut body_len_buf)
        .await
        .map_err(|err| quic_read_err("read-iroh-req-body-len", err))?;
    let body_len_u64 = u64::from_be_bytes(body_len_buf);
    let body_len = usize::try_from(body_len_u64).map_err(|_| {
        CasServerError::Protocol(CasHttpError::PayloadTooLarge {
            size: usize::MAX,
            max: MAX_CAS_OBJECT_BYTES,
        })
    })?;
    validate_payload_size(body_len)?;

    let mut body = vec![0_u8; body_len];
    if body_len > 0 {
        recv.read_exact(&mut body).await.map_err(|err| quic_read_err("read-iroh-req-body", err))?;
    }
    Ok((line, body))
}

async fn write_framed_response(send: &mut quinn::SendStream, status: u16, body: &[u8]) -> Result<(), CasServerError> {
    let body_len = u64::try_from(body.len()).map_err(|_| {
        CasServerError::Protocol(CasHttpError::PayloadTooLarge {
            size: body.len(),
            max: MAX_CAS_OBJECT_BYTES,
        })
    })?;
    send.write_all(&status.to_be_bytes())
        .await
        .map_err(|err| quic_write_err("write-iroh-resp-status", err))?;
    send.write_all(&body_len.to_be_bytes())
        .await
        .map_err(|err| quic_write_err("write-iroh-resp-len", err))?;
    if !body.is_empty() {
        send.write_all(body).await.map_err(|err| quic_write_err("write-iroh-resp-body", err))?;
    }
    send.finish().map_err(|err| CasServerError::Io {
        context: "finish-iroh-resp-stream".to_string(),
        source: std::io::Error::other(err.to_string()),
    })?;
    Ok(())
}

async fn read_framed_response(recv: &mut quinn::RecvStream) -> Result<(u16, Vec<u8>), CasServerError> {
    let mut status_buf = [0_u8; 2];
    recv.read_exact(&mut status_buf).await.map_err(|err| quic_read_err("read-iroh-resp-status", err))?;
    let status = u16::from_be_bytes(status_buf);

    let mut body_len_buf = [0_u8; 8];
    recv.read_exact(&mut body_len_buf).await.map_err(|err| quic_read_err("read-iroh-resp-len", err))?;
    let body_len_u64 = u64::from_be_bytes(body_len_buf);
    let body_len = usize::try_from(body_len_u64).map_err(|_| {
        CasServerError::Protocol(CasHttpError::PayloadTooLarge {
            size: usize::MAX,
            max: MAX_CAS_OBJECT_BYTES,
        })
    })?;
    validate_payload_size(body_len)?;

    let mut body = vec![0_u8; body_len];
    if body_len > 0 {
        recv.read_exact(&mut body).await.map_err(|err| quic_read_err("read-iroh-resp-body", err))?;
    }
    Ok((status, body))
}

fn quic_write_err(context: &str, err: quinn::WriteError) -> CasServerError {
    CasServerError::Io {
        context: context.to_string(),
        source: std::io::Error::other(err.to_string()),
    }
}

fn quic_read_err(context: &str, err: quinn::ReadExactError) -> CasServerError {
    CasServerError::Io {
        context: context.to_string(),
        source: std::io::Error::new(std::io::ErrorKind::UnexpectedEof, err.to_string()),
    }
}

/// Format a 32-byte Ed25519 endpoint ID as 64 lowercase hex characters.
#[must_use]
pub fn format_endpoint_id_hex(endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(IROH_ENDPOINT_ID_BYTES * 2);
    for &byte in endpoint_id {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    debug_assert_eq!(out.len(), IROH_ENDPOINT_ID_BYTES * 2);
    out
}

/// Format a 32-byte Ed25519 endpoint ID as `iroh://<64-lowercase-hex>`.
#[must_use]
pub fn format_iroh_uri(endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES]) -> String {
    let hex = format_endpoint_id_hex(endpoint_id);
    let mut out = String::with_capacity(IROH_URI_SCHEME.len() + hex.len());
    out.push_str(IROH_URI_SCHEME);
    out.push_str(&hex);
    out
}

fn validate_alpn(alpn: &str) -> Result<(), CasServerError> {
    if alpn.is_empty() || alpn.len() > MAX_ALPN_BYTES {
        return Err(CasServerError::Protocol(CasHttpError::TransportPolicyRejected(format!(
            "invalid-iroh-alpn-length:{}",
            alpn.len()
        ))));
    }
    debug_assert!(!alpn.is_empty() && alpn.len() <= MAX_ALPN_BYTES);
    Ok(())
}

fn fmt_remote_addr_debug(f: &mut fmt::Formatter<'_>, label: &str, remote_addr: SocketAddr) -> fmt::Result {
    f.debug_struct(label).field("remote_addr", &remote_addr).finish()
}

/// Bidirectional Ed25519-authenticated QUIC stream implementing Tokio [`AsyncRead`] and
/// [`AsyncWrite`], parameterized by connection-lifetime ownership (`M`).
pub struct QuicStream<M> {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    finish_context: &'static str,
    meta: M,
}

impl<M> QuicStream<M> {
    /// Mark the outgoing half of this bidirectional QUIC stream as finished (`FIN`).
    pub fn finish_send(&mut self) -> Result<(), CasServerError> {
        self.send.finish().map_err(|err| CasServerError::Io {
            context: self.finish_context.to_string(),
            source: std::io::Error::other(err.to_string()),
        })
    }
}

impl<M: Unpin> AsyncRead for QuicStream<M> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.get_mut().recv), cx, buf)
    }
}

impl<M: Unpin> AsyncWrite for QuicStream<M> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.get_mut().send), cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().send), cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.get_mut().send), cx)
    }
}

#[doc(hidden)]
pub struct QuicBiMeta {
    connection: quinn::Connection,
    client_endpoint: Option<Endpoint>,
    closed: bool,
}

impl Drop for QuicBiMeta {
    fn drop(&mut self) {
        if !self.closed {
            self.connection.close(1u32.into(), b"stream-dropped");
        }
    }
}

/// Bidirectional Ed25519-authenticated QUIC stream implementing Tokio [`AsyncRead`] and
/// [`AsyncWrite`], abstracting `quinn` stream and connection lifetime management.
pub type QuicBiStream = QuicStream<QuicBiMeta>;

impl fmt::Debug for QuicBiStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicBiStream")
            .field("remote_addr", &self.meta.connection.remote_address())
            .field("is_client", &self.meta.client_endpoint.is_some())
            .field("closed", &self.meta.closed)
            .finish()
    }
}

impl QuicBiStream {
    const fn from_server(send: quinn::SendStream, recv: quinn::RecvStream, connection: quinn::Connection) -> Self {
        Self {
            send,
            recv,
            finish_context: "finish-quic-bi-send-stream",
            meta: QuicBiMeta {
                connection,
                client_endpoint: None,
                closed: false,
            },
        }
    }

    const fn from_client(
        send: quinn::SendStream,
        recv: quinn::RecvStream,
        connection: quinn::Connection,
        endpoint: Endpoint,
    ) -> Self {
        Self {
            send,
            recv,
            finish_context: "finish-quic-bi-send-stream",
            meta: QuicBiMeta {
                connection,
                client_endpoint: Some(endpoint),
                closed: false,
            },
        }
    }

    /// Return the remote UDP socket address of the peer.
    #[must_use]
    pub fn remote_addr(&self) -> SocketAddr {
        self.meta.connection.remote_address()
    }

    /// Finish the outgoing QUIC stream and drain until the peer acknowledges closure
    /// (or `timeout` elapses), ensuring all in-flight response packets are delivered.
    pub async fn finish_and_drain(mut self, timeout: Duration) {
        let _ = self.send.finish();
        let _ = tokio::time::timeout(timeout, self.meta.connection.closed()).await;
        self.meta.closed = true;
    }

    /// Close the underlying QUIC connection with an explicit application code and reason,
    /// draining the client UDP endpoint when owned.
    pub async fn close_gracefully(mut self, code: u32, reason: &[u8]) {
        self.meta.closed = true;
        let _ = self.send.finish();
        self.meta.connection.close(code.into(), reason);
        if let Some(endpoint) = self.meta.client_endpoint.take() {
            endpoint.wait_idle().await;
        }
    }
}

#[doc(hidden)]
pub struct QuicAlpnMeta {
    remote_addr: SocketAddr,
}

/// Single bidirectional stream multiplexed over an established Ed25519-authenticated
/// QUIC/TLS 1.3 connection ([`QuicAlpnConnection`] or [`QuicAlpnClientSession`]).
///
/// Unlike [`QuicBiStream`], dropping a `QuicAlpnStream` only finishes/drops that stream
/// without closing the parent QUIC connection.
pub type QuicAlpnStream = QuicStream<QuicAlpnMeta>;

impl fmt::Debug for QuicAlpnStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_remote_addr_debug(f, "QuicAlpnStream", self.meta.remote_addr)
    }
}

impl QuicAlpnStream {
    const fn new(send: quinn::SendStream, recv: quinn::RecvStream, remote_addr: SocketAddr) -> Self {
        Self {
            send,
            recv,
            finish_context: "finish-quic-alpn-send-stream",
            meta: QuicAlpnMeta { remote_addr },
        }
    }

    /// Return the remote UDP socket address of the peer.
    #[must_use]
    pub const fn remote_addr(&self) -> SocketAddr {
        self.meta.remote_addr
    }

    /// Abort the outgoing half of this bidirectional QUIC stream with an application error code.
    pub fn reset_send(&mut self, code: u32) {
        let _ = self.send.reset(code.into());
    }

    /// Abort the incoming half of this bidirectional QUIC stream with an application error code.
    pub fn stop_recv(&mut self, code: u32) {
        let _ = self.recv.stop(code.into());
    }
}

/// Accepted server-side Ed25519-authenticated QUIC/TLS 1.3 connection capable of serving
/// multiple sequential or bounded concurrent bidirectional [`QuicAlpnStream`]s over a single
/// handshake (up to [`MAX_CONCURRENT_STREAMS_PER_QUIC_CONN`]).
#[derive(Clone)]
pub struct QuicAlpnConnection {
    connection: quinn::Connection,
    remote_addr: SocketAddr,
}

impl fmt::Debug for QuicAlpnConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_remote_addr_debug(f, "QuicAlpnConnection", self.remote_addr)
    }
}

impl QuicAlpnConnection {
    /// Return the remote UDP socket address of the connected peer.
    #[must_use]
    pub const fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    /// Accept the next bidirectional stream opened by the peer on this authenticated connection.
    ///
    /// Returns `Ok(None)` when the peer closes the connection cleanly (`ApplicationClosed`) or the
    /// connection was closed locally.
    pub async fn accept_bi(&self) -> Result<Option<QuicAlpnStream>, CasServerError> {
        match self.connection.accept_bi().await {
            Ok((send, recv)) => Ok(Some(QuicAlpnStream::new(send, recv, self.remote_addr))),
            Err(quinn::ConnectionError::ApplicationClosed(_) | quinn::ConnectionError::LocallyClosed) => Ok(None),
            Err(err) => Err(CasServerError::Io {
                context: format!("quic-alpn-conn-accept-bi:{}", self.remote_addr),
                source: std::io::Error::other(err.to_string()),
            }),
        }
    }

    /// Wait up to `timeout` for the peer to finish draining and close the connection cleanly.
    pub async fn wait_closed(&self, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, self.connection.closed()).await;
    }

    /// Close this QUIC connection with an explicit application error code and reason.
    pub fn close(&self, code: u32, reason: &[u8]) {
        self.connection.close(code.into(), reason);
    }
}

/// Reusable client-side Ed25519-authenticated QUIC/TLS 1.3 session over a custom ALPN.
///
/// Performs exactly one TLS 1.3 / Ed25519 peer-verification handshake upon creation and
/// allows opening multiple independent bidirectional [`QuicAlpnStream`]s sequentially or
/// concurrently via `&self` / `Arc<Self>` on that single authenticated connection.
pub struct QuicAlpnClientSession {
    connection: quinn::Connection,
    endpoint: Endpoint,
    remote_addr: SocketAddrV4,
    endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
    alpn: String,
    handshake_count: u64,
    streams_opened: AtomicU64,
    closed: AtomicBool,
}

impl fmt::Debug for QuicAlpnClientSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicAlpnClientSession")
            .field("remote_addr", &self.remote_addr)
            .field("endpoint_id", &self.endpoint_id_hex())
            .field("alpn", &self.alpn)
            .field("handshake_count", &self.handshake_count)
            .field("streams_opened", &self.streams_opened())
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish()
    }
}

impl QuicAlpnClientSession {
    /// Return the remote UDP socket address of the authenticated peer.
    #[must_use]
    pub const fn remote_addr(&self) -> SocketAddr {
        SocketAddr::V4(self.remote_addr)
    }

    /// Return the verified 32-byte Ed25519 endpoint ID of the peer.
    #[must_use]
    pub const fn endpoint_id(&self) -> [u8; IROH_ENDPOINT_ID_BYTES] {
        self.endpoint_id
    }

    /// Return the verified 64-character lowercase hex Ed25519 endpoint ID of the peer.
    #[must_use]
    pub fn endpoint_id_hex(&self) -> String {
        format_endpoint_id_hex(&self.endpoint_id)
    }

    /// Return the TLS 1.3 ALPN protocol negotiated for this session.
    #[must_use]
    pub fn alpn(&self) -> &str {
        &self.alpn
    }

    /// Return the number of TLS 1.3 / Ed25519 handshakes performed by this session (always `1`).
    #[must_use]
    pub const fn handshake_count(&self) -> u64 {
        self.handshake_count
    }

    /// Return the number of bidirectional streams opened on this session.
    #[must_use]
    pub fn streams_opened(&self) -> u64 {
        self.streams_opened.load(Ordering::Relaxed)
    }

    /// Open a fresh bidirectional stream on this established Ed25519-authenticated QUIC session
    /// without performing any additional TLS 1.3 handshake.
    ///
    /// Safe to invoke concurrently across tasks sharing `&Self` or `Arc<Self>`.
    pub async fn open_bi(&self) -> Result<QuicAlpnStream, CasServerError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(CasServerError::Io {
                context: format!("quic-alpn-session-closed:{}", self.remote_addr),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "quic alpn client session already closed",
                ),
            });
        }
        let (send, recv) = self.connection.open_bi().await.map_err(|err| CasServerError::Io {
            context: format!("quic-alpn-open-bi:{}", self.remote_addr),
            source: std::io::Error::other(err.to_string()),
        })?;
        let opened = self.streams_opened.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        debug_assert_eq!(self.handshake_count, 1);
        debug_assert!(opened > 0);
        Ok(QuicAlpnStream::new(send, recv, SocketAddr::V4(self.remote_addr)))
    }

    /// Immediately signal closure of the underlying QUIC connection with an application code and
    /// reason without waiting for the UDP endpoint to drain.
    pub fn close(&self, code: u32, reason: &[u8]) {
        self.closed.store(true, Ordering::Release);
        self.connection.close(code.into(), reason);
    }

    /// Close the QUIC session cleanly via shared reference (`&self` / `Arc<Self>`) and drain the
    /// client UDP endpoint.
    pub async fn close_and_wait_idle(&self, code: u32, reason: &[u8]) {
        self.close(code, reason);
        self.endpoint.wait_idle().await;
    }

    /// Close the QUIC session cleanly with an application code and drain the client UDP endpoint.
    pub async fn close_gracefully(self, code: u32, reason: &[u8]) {
        self.close_and_wait_idle(code, reason).await;
    }
}

impl Drop for QuicAlpnClientSession {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.connection.close(1u32.into(), b"session-dropped");
        }
    }
}

/// Reusable Ed25519-authenticated QUIC/TLS 1.3 listener bound to a single custom ALPN
/// (e.g., `/onix/mantle-delta/1`).
pub struct QuicAlpnServer {
    endpoint: Endpoint,
    local_addr: SocketAddrV4,
    endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
    alpn: String,
    accepted_connections: AtomicU64,
}

impl fmt::Debug for QuicAlpnServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicAlpnServer")
            .field("local_addr", &self.local_addr)
            .field("endpoint_id", &self.endpoint_id_hex())
            .field("alpn", &self.alpn)
            .field("accepted_connections", &self.accepted_connections())
            .finish()
    }
}

impl QuicAlpnServer {
    /// Return the bound IPv4 UDP socket address of this QUIC listener.
    #[must_use]
    pub const fn local_addr_v4(&self) -> SocketAddrV4 {
        self.local_addr
    }

    /// Return the bound UDP socket address of this QUIC listener.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        SocketAddr::V4(self.local_addr)
    }

    /// Return the 32-byte Ed25519 public key (endpoint ID) authenticating this server.
    #[must_use]
    pub const fn endpoint_id(&self) -> [u8; IROH_ENDPOINT_ID_BYTES] {
        self.endpoint_id
    }

    /// Return the 64-character lowercase hex Ed25519 endpoint ID for this server.
    #[must_use]
    pub fn endpoint_id_hex(&self) -> String {
        format_endpoint_id_hex(&self.endpoint_id)
    }

    /// Return the canonical `iroh://<64-hex>` URI for this server.
    #[must_use]
    pub fn iroh_uri(&self) -> String {
        format_iroh_uri(&self.endpoint_id)
    }

    /// Return the TLS 1.3 ALPN protocol identifier enforced by this server.
    #[must_use]
    pub fn alpn(&self) -> &str {
        &self.alpn
    }

    /// Return the total number of TLS 1.3 / Ed25519 QUIC connections accepted by this server.
    #[must_use]
    pub fn accepted_connections(&self) -> u64 {
        self.accepted_connections.load(Ordering::Relaxed)
    }

    /// Accept the next incoming authenticated QUIC connection without restricting it to a single
    /// stream, allowing the caller to accept multiple bidirectional [`QuicAlpnStream`]s on the
    /// same connection via [`QuicAlpnConnection::accept_bi`].
    ///
    /// Returns `None` once the server endpoint has been closed. Handshake failures (such as wrong
    /// ALPN or peer certificate rejection) and handshake timeouts are returned as `Some(Err(...))`.
    pub async fn accept_connection(&self) -> Option<Result<QuicAlpnConnection, CasServerError>> {
        let incoming = self.endpoint.accept().await?;
        let remote_addr = incoming.remote_address();
        let accepted = tokio::time::timeout(DEFAULT_IROH_TIMEOUT.as_duration(), async move {
            let connection = incoming.await.map_err(|err| CasServerError::Io {
                context: format!("quic-alpn-server-handshake:{remote_addr}"),
                source: std::io::Error::new(std::io::ErrorKind::ConnectionAborted, err.to_string()),
            })?;
            Ok(QuicAlpnConnection {
                connection,
                remote_addr,
            })
        })
        .await;

        match accepted {
            Ok(Ok(conn)) => {
                let _ = self.accepted_connections.fetch_add(1, Ordering::Relaxed);
                Some(Ok(conn))
            }
            Ok(Err(err)) => Some(Err(err)),
            Err(_) => Some(Err(CasServerError::Io {
                context: format!("quic-alpn-server-accept-timeout:{remote_addr}"),
                source: std::io::Error::new(std::io::ErrorKind::TimedOut, "quic alpn accept timed out"),
            })),
        }
    }

    /// Accept the next incoming QUIC connection and its first bidirectional stream.
    ///
    /// Returns `None` once the server endpoint has been closed. Handshake failures
    /// (such as wrong ALPN or peer certificate rejection) and stream timeouts are
    /// returned as `Some(Err(...))`.
    pub async fn accept_bi(&self) -> Option<Result<(QuicBiStream, SocketAddr), CasServerError>> {
        let incoming = self.endpoint.accept().await?;
        let remote_addr = incoming.remote_address();
        let accepted = tokio::time::timeout(DEFAULT_IROH_TIMEOUT.as_duration(), async move {
            let connection = incoming.await.map_err(|err| CasServerError::Io {
                context: format!("quic-alpn-server-handshake:{remote_addr}"),
                source: std::io::Error::new(std::io::ErrorKind::ConnectionAborted, err.to_string()),
            })?;
            let (send, recv) = connection.accept_bi().await.map_err(|err| CasServerError::Io {
                context: format!("quic-alpn-server-accept-bi:{remote_addr}"),
                source: std::io::Error::other(err.to_string()),
            })?;
            Ok((QuicBiStream::from_server(send, recv, connection), remote_addr))
        })
        .await;

        match accepted {
            Ok(Ok(pair)) => {
                let _ = self.accepted_connections.fetch_add(1, Ordering::Relaxed);
                Some(Ok(pair))
            }
            Ok(Err(err)) => Some(Err(err)),
            Err(_) => Some(Err(CasServerError::Io {
                context: format!("quic-alpn-server-accept-timeout:{remote_addr}"),
                source: std::io::Error::new(std::io::ErrorKind::TimedOut, "quic alpn accept timed out"),
            })),
        }
    }

    /// Close the QUIC endpoint cleanly and wait for active connections to drain.
    pub async fn close(&self) {
        self.endpoint.close(0u32.into(), b"shutdown");
        self.endpoint.wait_idle().await;
    }
}

/// Bind an Ed25519-authenticated QUIC/TLS 1.3 server on `listen_addr` for custom `alpn`.
///
/// Enforces private LAN (RFC 1918), Tailscale CGNAT (`100.64.0.0/10`), or IPv4 loopback
/// bind policy via [`validate_iroh_cas_bind_addr`]. Uses `secret_key_bytes` when provided
/// or generates a fresh CSPRNG ephemeral Ed25519 key when `None`.
///
/// Must be called from within an active Tokio runtime context.
pub fn bind_quic_alpn_server(
    listen_addr: SocketAddr,
    secret_key_bytes: Option<[u8; IROH_ENDPOINT_ID_BYTES]>,
    alpn: &str,
) -> Result<QuicAlpnServer, CasServerError> {
    let bind_addr = validate_iroh_cas_bind_addr(listen_addr)?;
    validate_alpn(alpn)?;
    let signing_key = match secret_key_bytes {
        Some(seed) => SigningKey::from_bytes(&seed),
        None => load_or_generate_iroh_signing_key(None)?,
    };
    let endpoint_id = signing_key.verifying_key().to_bytes();
    let server_config = build_quinn_server_config_for_alpn(&signing_key, alpn)?;

    let endpoint = Endpoint::server(server_config, SocketAddr::V4(bind_addr)).map_err(|source| CasServerError::Io {
        context: format!("bind-quic-alpn-server:{bind_addr}"),
        source,
    })?;
    let local_raw = endpoint.local_addr().map_err(|source| CasServerError::Io {
        context: "quic-alpn-server-local-addr".to_string(),
        source,
    })?;
    let local_addr = validate_iroh_cas_bind_addr(local_raw)?;
    debug_assert!(local_addr.port() > 0);

    Ok(QuicAlpnServer {
        endpoint,
        local_addr,
        endpoint_id,
        alpn: alpn.to_string(),
        accepted_connections: AtomicU64::new(0),
    })
}

/// Bind an Ed25519-authenticated QUIC/TLS 1.3 server for `alpn`, loading (or creating)
/// the 32-byte Ed25519 signing key from `secret_key_file` or generating an ephemeral key
/// when `None`.
///
/// Must be called from within an active Tokio runtime context.
pub fn bind_quic_alpn_server_from_key_file(
    listen_addr: SocketAddr,
    secret_key_file: Option<&std::path::Path>,
    alpn: &str,
) -> Result<QuicAlpnServer, CasServerError> {
    let signing_key = load_or_generate_iroh_signing_key(secret_key_file)?;
    bind_quic_alpn_server(listen_addr, Some(signing_key.to_bytes()), alpn)
}

async fn dial_quic_alpn_connection(
    peer_addr: SocketAddr,
    expected_endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
    alpn: &str,
) -> Result<(quinn::Connection, Endpoint, SocketAddrV4), CasServerError> {
    let validated_peer = validate_iroh_cas_bind_addr(peer_addr)?;
    validate_alpn(alpn)?;
    let client_config = build_quinn_client_config(expected_endpoint_id, alpn)?;

    let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
    let mut endpoint = Endpoint::client(bind_addr).map_err(|source| CasServerError::Io {
        context: "bind-quic-alpn-client-udp".to_string(),
        source,
    })?;
    endpoint.set_default_client_config(client_config);

    let connecting =
        endpoint.connect(SocketAddr::V4(validated_peer), IROH_SNI_HOST).map_err(|err| CasServerError::Io {
            context: format!("quic-alpn-connect-init:{validated_peer}"),
            source: std::io::Error::other(err.to_string()),
        })?;
    let connection = connecting.await.map_err(|err| CasServerError::Io {
        context: format!("quic-alpn-ed25519-handshake:{validated_peer}"),
        source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, err.to_string()),
    })?;

    debug_assert!(validated_peer.port() > 0);
    Ok((connection, endpoint, validated_peer))
}

/// Connect to an Ed25519-authenticated QUIC/TLS 1.3 peer at `peer_addr` over `alpn`,
/// cryptographically verifying `expected_endpoint_id` during the TLS 1.3 handshake,
/// and return a reusable [`QuicAlpnClientSession`] supporting multiple bidirectional streams
/// over that single authenticated connection (`handshake_count() == 1`).
///
/// Fails closed if `peer_addr` violates private LAN / Tailscale / loopback policy, if
/// the peer's Ed25519 certificate does not match `expected_endpoint_id`, or if ALPN
/// negotiation fails.
pub async fn connect_quic_alpn_session(
    peer_addr: SocketAddr,
    expected_endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
    alpn: &str,
) -> Result<QuicAlpnClientSession, CasServerError> {
    let (connection, endpoint, validated_peer) =
        dial_quic_alpn_connection(peer_addr, expected_endpoint_id, alpn).await?;
    Ok(QuicAlpnClientSession {
        connection,
        endpoint,
        remote_addr: validated_peer,
        endpoint_id: expected_endpoint_id,
        alpn: alpn.to_string(),
        handshake_count: 1,
        streams_opened: AtomicU64::new(0),
        closed: AtomicBool::new(false),
    })
}

/// Connect to an Ed25519-authenticated QUIC/TLS 1.3 peer at `peer_addr` over `alpn`,
/// cryptographically verifying `expected_endpoint_id` during the TLS 1.3 handshake,
/// and return an open bidirectional [`QuicBiStream`].
///
/// Fails closed if `peer_addr` violates private LAN / Tailscale / loopback policy, if
/// the peer's Ed25519 certificate does not match `expected_endpoint_id`, or if ALPN
/// negotiation fails.
pub async fn connect_quic_alpn_bi(
    peer_addr: SocketAddr,
    expected_endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
    alpn: &str,
) -> Result<QuicBiStream, CasServerError> {
    let (connection, endpoint, validated_peer) =
        dial_quic_alpn_connection(peer_addr, expected_endpoint_id, alpn).await?;

    let (send, recv) = connection.open_bi().await.map_err(|err| CasServerError::Io {
        context: format!("quic-alpn-open-bi:{validated_peer}"),
        source: std::io::Error::other(err.to_string()),
    })?;

    Ok(QuicBiStream::from_client(send, recv, connection, endpoint))
}

fn build_quinn_server_config(signing_key: &SigningKey) -> Result<quinn::ServerConfig, CasServerError> {
    build_quinn_server_config_for_alpn(signing_key, IROH_CAS_ALPN)
}

fn build_quinn_server_config_for_alpn(
    signing_key: &SigningKey,
    alpn: &str,
) -> Result<quinn::ServerConfig, CasServerError> {
    validate_alpn(alpn)?;
    let cert_der = build_ed25519_self_signed_cert_der(signing_key);
    let key_der = build_ed25519_pkcs8_der(signing_key);
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let mut tls_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| CasServerError::Io {
            context: "iroh-tls-server-protocol".to_string(),
            source: std::io::Error::other(err.to_string()),
        })?
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(cert_der)], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)))
        .map_err(|err| CasServerError::Io {
            context: "iroh-tls-server-cert".to_string(),
            source: std::io::Error::other(err.to_string()),
        })?;
    tls_config.alpn_protocols = vec![alpn.as_bytes().to_vec()];
    tls_config.max_early_data_size = 0;

    let quic_crypto = QuicServerConfig::try_from(tls_config).map_err(|err| CasServerError::Io {
        context: "iroh-quic-server-crypto".to_string(),
        source: std::io::Error::other(err.to_string()),
    })?;
    Ok(quinn::ServerConfig::with_crypto(Arc::new(quic_crypto)))
}

fn build_quinn_client_config(
    expected_endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
    alpn: &str,
) -> Result<quinn::ClientConfig, CasServerError> {
    validate_alpn(alpn)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(IrohEndpointCertVerifier {
        expected_endpoint_id,
        provider: Arc::clone(&provider),
    });

    let mut tls_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| CasServerError::Io {
            context: "iroh-tls-client-protocol".to_string(),
            source: std::io::Error::other(err.to_string()),
        })?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![alpn.as_bytes().to_vec()];

    let quic_crypto = QuicClientConfig::try_from(tls_config).map_err(|err| CasServerError::Io {
        context: "iroh-quic-client-crypto".to_string(),
        source: std::io::Error::other(err.to_string()),
    })?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    if let Ok(idle_timeout) = quinn::IdleTimeout::try_from(Duration::from_secs(60)) {
        transport.max_idle_timeout(Some(idle_timeout));
    }
    client_config.transport_config(Arc::new(transport));
    Ok(client_config)
}

#[derive(Debug)]
struct IrohEndpointCertVerifier {
    expected_endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for IrohEndpointCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let (tbs_der, sig_bytes) = parse_x509_outer_ed25519(end_entity.as_ref())
            .ok_or(rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        let pubkey = extract_ed25519_pubkey_from_tbs(tbs_der)
            .ok_or(rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        if pubkey != self.expected_endpoint_id {
            return Err(rustls::Error::InvalidCertificate(CertificateError::NotValidForName));
        }
        let verifying_key = VerifyingKey::from_bytes(&self.expected_endpoint_id)
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        let signature = Signature::from_slice(sig_bytes)
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::BadSignature))?;
        verifying_key
            .verify(tbs_der, &signature)
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::BadSignature))?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

fn build_ed25519_pkcs8_der(signing_key: &SigningKey) -> Vec<u8> {
    let mut der = Vec::with_capacity(48);
    der.extend_from_slice(&[
        0x30, 0x2e, // SEQUENCE (46 bytes)
        0x02, 0x01, 0x00, // INTEGER 0 (v1)
        0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, // AlgorithmIdentifier (Ed25519)
        0x04, 0x22, // OCTET STRING (34 bytes)
        0x04, 0x20, // CurvePrivateKey OCTET STRING (32 bytes)
    ]);
    der.extend_from_slice(&signing_key.to_bytes());
    assert_eq!(der.len(), 48);
    der
}

fn build_ed25519_self_signed_cert_der(signing_key: &SigningKey) -> Vec<u8> {
    let pubkey = signing_key.verifying_key().to_bytes();

    // Name: CN=mantle-iroh
    let cn_name: &[u8] = &[
        0x30, 0x16, // SEQUENCE (22)
        0x31, 0x14, // SET (20)
        0x30, 0x12, // SEQUENCE (18)
        0x06, 0x03, 0x55, 0x04, 0x03, // OID commonName (2.5.4.3)
        0x0c, 0x0b, b'm', b'a', b'n', b't', b'l', b'e', b'-', b'i', b'r', b'o', b'h',
    ];

    // Validity: 2020-01-01T00:00:00Z .. 2099-12-31T23:59:59Z
    let validity: &[u8] = &[
        0x30, 0x22, // SEQUENCE (34)
        0x18, 0x0f, b'2', b'0', b'2', b'0', b'0', b'1', b'0', b'1', b'0', b'0', b'0', b'0', b'0', b'0', b'Z', 0x18,
        0x0f, b'2', b'0', b'9', b'9', b'1', b'2', b'3', b'1', b'2', b'3', b'5', b'9', b'5', b'9', b'Z',
    ];

    let mut tbs_body = Vec::with_capacity(160);
    tbs_body.extend_from_slice(&[0xa0, 0x03, 0x02, 0x01, 0x02]); // version v3 (2)
    tbs_body.extend_from_slice(&[0x02, 0x01, 0x01]); // serialNumber 1
    tbs_body.extend_from_slice(ED25519_ALG_ID_DER); // signature
    tbs_body.extend_from_slice(cn_name); // issuer
    tbs_body.extend_from_slice(validity); // validity
    tbs_body.extend_from_slice(cn_name); // subject
    tbs_body.extend_from_slice(ED25519_SPKI_PREFIX); // subjectPublicKeyInfo prefix
    tbs_body.extend_from_slice(&pubkey); // 32-byte Ed25519 public key

    let tbs_der = der_wrap(0x30, &tbs_body);
    let signature = signing_key.sign(&tbs_der);

    let mut cert_body = Vec::with_capacity(tbs_der.len() + ED25519_ALG_ID_DER.len() + 67);
    cert_body.extend_from_slice(&tbs_der);
    cert_body.extend_from_slice(ED25519_ALG_ID_DER);
    cert_body.extend_from_slice(&[0x03, 0x41, 0x00]); // BIT STRING (65 bytes: 0 unused + 64 sig)
    cert_body.extend_from_slice(&signature.to_bytes());

    der_wrap(0x30, &cert_body)
}

fn der_wrap(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 4);
    out.push(tag);
    if content.len() < 128 {
        out.push(content.len() as u8);
    } else if content.len() < 256 {
        out.push(0x81);
        out.push(content.len() as u8);
    } else {
        out.push(0x82);
        out.push((content.len() >> 8) as u8);
        out.push((content.len() & 0xff) as u8);
    }
    out.extend_from_slice(content);
    out
}

struct DerTlv<'a> {
    tag: u8,
    full: &'a [u8],
    value: &'a [u8],
    rest: &'a [u8],
}

fn read_der_tlv(input: &[u8]) -> Option<DerTlv<'_>> {
    let &tag = input.first()?;
    let &first_len = input.get(1)?;
    let (header_len, value_len) = if first_len < 0x80 {
        (2usize, usize::from(first_len))
    } else if first_len == 0x81 {
        let &len = input.get(2)?;
        (3usize, usize::from(len))
    } else if first_len == 0x82 {
        let &hi = input.get(2)?;
        let &lo = input.get(3)?;
        (4usize, (usize::from(hi) << 8) | usize::from(lo))
    } else {
        return None;
    };
    let end = header_len.checked_add(value_len)?;
    if end > input.len() {
        return None;
    }
    Some(DerTlv {
        tag,
        full: &input[..end],
        value: &input[header_len..end],
        rest: &input[end..],
    })
}

fn parse_x509_outer_ed25519(cert_der: &[u8]) -> Option<(&[u8], &[u8])> {
    let outer = read_der_tlv(cert_der)?;
    if outer.tag != 0x30 || !outer.rest.is_empty() {
        return None;
    }
    let tbs = read_der_tlv(outer.value)?;
    if tbs.tag != 0x30 {
        return None;
    }
    let alg = read_der_tlv(tbs.rest)?;
    if alg.tag != 0x30 || alg.full != ED25519_ALG_ID_DER {
        return None;
    }
    let sig = read_der_tlv(alg.rest)?;
    if sig.tag != 0x03 || !sig.rest.is_empty() || sig.value.len() != 65 || sig.value[0] != 0x00 {
        return None;
    }
    Some((tbs.full, &sig.value[1..]))
}

fn extract_ed25519_pubkey_from_tbs(tbs_der: &[u8]) -> Option<[u8; IROH_ENDPOINT_ID_BYTES]> {
    let tbs = read_der_tlv(tbs_der)?;
    if tbs.tag != 0x30 || !tbs.rest.is_empty() {
        return None;
    }
    let mut cursor = tbs.value;
    // Skip optional [0] version
    if cursor.first() == Some(&0xa0) {
        cursor = read_der_tlv(cursor)?.rest;
    }
    // Skip serialNumber, signature, issuer, validity, subject (5 elements)
    for _ in 0..5 {
        cursor = read_der_tlv(cursor)?.rest;
    }
    // Next element is SubjectPublicKeyInfo
    let spki = read_der_tlv(cursor)?;
    if spki.tag != 0x30
        || spki.full.len() != ED25519_SPKI_PREFIX.len() + IROH_ENDPOINT_ID_BYTES
        || !spki.full.starts_with(ED25519_SPKI_PREFIX)
    {
        return None;
    }
    let mut key = [0_u8; IROH_ENDPOINT_ID_BYTES];
    key.copy_from_slice(&spki.full[ED25519_SPKI_PREFIX.len()..]);
    Some(key)
}

#[cfg(test)]
mod tests {
    use crunch_rust_cache_core::bao_stream::BaoResumeAccumulator;
    use crunch_rust_cache_core::bao_stream::compute_missing_chunk_ranges;
    use crunch_rust_cache_core::bao_stream::compute_outboard;
    use crunch_rust_cache_core::bao_stream::encode_verified_range;

    use super::*;

    fn deterministic_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut state = seed;
        for _ in 0..len {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            out.push((state >> 56) as u8);
        }
        out
    }

    #[test]
    fn loopback_iroh_quic_bao_verified_streaming_multi_chunk_matches_blake3_root() {
        let store_dir = tempfile::tempdir().expect("tempdir");
        let signing_key = SigningKey::from_bytes(&[0x42_u8; 32]);
        let server = CasIrohServer::bind(
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            store_dir.path().to_path_buf(),
            &signing_key,
        )
        .expect("bind server");
        let handle = server.spawn().expect("spawn server");

        let client = CasIrohClient::with_default_timeout().expect("create client");
        client
            .register_peer(handle.endpoint_id(), SocketAddr::V4(handle.local_addr()))
            .expect("register peer");

        // Test 0-byte, exact 16 KiB, and >64 KiB (100_000 bytes + 128 KiB) payloads.
        for &(size, seed) in &[(0_usize, 1_u64), (513, 2), (16_384, 3), (100_000, 4), (131_072, 5)] {
            let payload = deterministic_bytes(size, seed);
            let object_id = CasObjectId::from_bytes(&payload);

            // Upload via existing PUT frame (backwards compatibility + eager outboard persistence).
            client
                .put_object(&handle.endpoint_id(), IROH_CAS_ALPN, &object_id, &payload)
                .expect("put object over iroh quic");

            // Fetch via Bao-verified chunk streaming over Ed25519-pinned QUIC.
            let fetched = client
                .fetch_verified_stream(&handle.endpoint_id(), &object_id)
                .expect("bao verified stream fetch")
                .expect("object must be found");
            assert_eq!(fetched, payload);
            assert_eq!(CasObjectId::from_bytes(&fetched), object_id);

            // Confirm legacy GET still returns identical bytes on the same server.
            let legacy = client
                .get_object(&handle.endpoint_id(), IROH_CAS_ALPN, &object_id)
                .expect("legacy get object")
                .expect("object found via legacy get");
            assert_eq!(legacy, payload);

            // Confirm lightweight Bao outboard was persisted on disk.
            let outboard_file = store_dir
                .path()
                .join(OUTBOARDS_SUBDIR)
                .join(object_id.shard_prefix())
                .join(format!("{}.bao", object_id.as_str()));
            assert!(outboard_file.is_file(), "expected persisted outboard at {}", outboard_file.display());
        }

        // Confirm 404 Not Found returns Ok(None) cleanly.
        let missing_id = CasObjectId::from_bytes(b"definitely-not-stored");
        assert_eq!(client.fetch_verified_stream(&handle.endpoint_id(), &missing_id).expect("404 fetch"), None);

        handle.shutdown();
    }

    #[test]
    fn loopback_iroh_quic_resumable_two_part_range_fetch_reassembles_and_verifies() {
        let store_dir = tempfile::tempdir().expect("tempdir");
        let signing_key = SigningKey::from_bytes(&[0x77_u8; 32]);
        let server = CasIrohServer::bind(
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            store_dir.path().to_path_buf(),
            &signing_key,
        )
        .expect("bind server");
        let handle = server.spawn().expect("spawn server");

        let client = CasIrohClient::with_default_timeout().expect("create client");
        client
            .register_peer(handle.endpoint_id(), SocketAddr::V4(handle.local_addr()))
            .expect("register peer");

        // 131_072 + 5_000 bytes = 9 chunk groups (8 full 16 KiB + 1 partial 5_000-byte group).
        let payload = deterministic_bytes(136_072, 0xfeed_face);
        let object_id = CasObjectId::from_bytes(&payload);
        let expected_root = blake3::hash(&payload);

        // Seed object directly into store without pre-existing outboard to exercise on-demand computation.
        let direct_store = CasDirectoryStore::open(store_dir.path().to_path_buf()).expect("open store");
        direct_store.put(&object_id, &payload).expect("seed store");

        // Part 1: fetch first half (chunk groups 0..4) over loopback Ed25519 Iroh QUIC.
        let first_half_range = BaoChunkRange::new(0, Some(4)).expect("range 0..4");
        let part1 = client
            .fetch_verified_range(&handle.endpoint_id(), &object_id, first_half_range)
            .expect("fetch part 1")
            .expect("part 1 found");
        assert_eq!(part1.total_len, payload.len() as u64);
        assert_eq!(part1.verified_groups, vec![0, 1, 2, 3]);
        assert_eq!(part1.data, payload[..(4 * 16_384)]);

        let mut acc = BaoResumeAccumulator::new(expected_root, part1.total_len).expect("accumulator");
        acc.insert_verified_slice(&part1).expect("insert part 1");

        // Plan missing ranges purely from received chunk groups.
        let missing = compute_missing_chunk_ranges(part1.total_len, &acc.received_groups());
        assert_eq!(missing, vec![BaoChunkRange {
            start_group: 4,
            end_group: Some(9),
        }]);
        assert!(!acc.is_complete());

        // Part 2: resume from chunk group 4..9 with zero redundant re-transfer.
        for range in missing {
            let part2 = client
                .fetch_verified_range(&handle.endpoint_id(), &object_id, range)
                .expect("fetch part 2")
                .expect("part 2 found");
            assert_eq!(part2.verified_groups, vec![4, 5, 6, 7, 8]);
            assert_eq!(part2.data, payload[(4 * 16_384)..]);
            acc.insert_verified_slice(&part2).expect("insert part 2");
        }

        assert!(acc.is_complete());
        let reassembled = acc.finish().expect("finish reassembly");
        assert_eq!(reassembled, payload);
        assert_eq!(blake3::hash(&reassembled), expected_root);

        handle.shutdown();
    }

    #[test]
    fn loopback_iroh_quic_tampered_bao_chunk_fails_closed_mid_stream() {
        // Spawn a rogue Ed25519 QUIC peer that flips 1 bit in chunk group 3 of an 8-group (128 KiB) blob.
        let payload = deterministic_bytes(8 * 16_384, 0xbadc_0ffe);
        let object_id = CasObjectId::from_bytes(&payload);
        let outboard = compute_outboard(&payload).expect("outboard");
        let mut encoded = encode_verified_range(&payload, &outboard, BaoChunkRange::all()).expect("encode");

        // Locate chunk group 3 in the encoded Bao stream (skipping 8-byte header + parent pairs + groups
        // 0..2).
        let mut cursor = 8_usize;
        let mut group = 0_u64;
        let mut target_wire_offset = None;
        let mut encoder = BaoStreamEncoder::new(&payload, &outboard, BaoChunkRange::all()).expect("encoder");
        while let Some(frame) = encoder.next_frame().expect("frame") {
            match frame {
                BaoEncodedFrame::Parent(_) => cursor += 64,
                BaoEncodedFrame::Leaf(bytes) => {
                    if group == 3 {
                        target_wire_offset = Some(cursor);
                        break;
                    }
                    cursor += bytes.len();
                    group += 1;
                }
            }
        }
        let flip_at = target_wire_offset.expect("group 3 offset") + 42;
        encoded[flip_at] ^= 0x01;

        let rogue_key = SigningKey::from_bytes(&[0x99_u8; 32]);
        let rogue_endpoint_id = rogue_key.verifying_key().to_bytes();
        let server_config = build_quinn_server_config(&rogue_key).expect("rogue server config");

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<SocketAddrV4>();
        let rogue_thread = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
            rt.block_on(async move {
                let ep = Endpoint::server(server_config, SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
                    .expect("bind rogue endpoint");
                let local = match ep.local_addr().expect("local addr") {
                    SocketAddr::V4(v4) => v4,
                    SocketAddr::V6(_) => panic!("expected ipv4"),
                };
                let _ = ready_tx.send(local);
                if let Some(incoming) = ep.accept().await
                    && let Ok(conn) = incoming.await
                    && let Ok((mut send, mut recv)) = conn.accept_bi().await
                {
                    let _ = read_framed_request(&mut recv).await;
                    let _ = send.write_all(&200_u16.to_be_bytes()).await;
                    let _ = send.write_all(&encoded).await;
                    let _ = send.finish();
                    let _ = conn.closed().await;
                }
                ep.wait_idle().await;
            });
        });

        let rogue_addr = ready_rx.recv().expect("rogue bound addr");
        let client = CasIrohClient::with_default_timeout().expect("client");
        client.register_peer(rogue_endpoint_id, SocketAddr::V4(rogue_addr)).expect("register rogue peer");

        let mut verified_before_abort = Vec::new();
        let err = client
            .fetch_verified_range_with_handler(&rogue_endpoint_id, &object_id, BaoChunkRange::all(), |chunk| {
                verified_before_abort.push(chunk.group_index);
                Ok(())
            })
            .expect_err("tampered chunk over QUIC must fail closed mid-stream");

        assert!(
            matches!(err, CasServerError::Protocol(CasHttpError::DigestMismatch { .. })),
            "expected DigestMismatch, got: {err}"
        );
        // Only chunk groups 0, 1, 2 were verified before chunk group 3 failed closed immediately!
        assert_eq!(verified_before_abort, vec![0, 1, 2]);

        let _ = rogue_thread.join();
    }

    #[test]
    fn quic_alpn_bi_stream_roundtrip_rejects_wrong_endpoint_id_and_wrong_alpn() {
        use crunch_rust_cache_core::cas_http::IROH_DELTA_ALPN;
        use tokio::io::AsyncReadExt as _;
        use tokio::io::AsyncWriteExt as _;

        fn assert_stream_bounds<T: AsyncRead + AsyncWrite + Unpin + Send>() {}
        assert_stream_bounds::<QuicBiStream>();

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
        rt.block_on(async {
            // 1. Bind Ed25519 QUIC server on custom ALPN `/onix/mantle-delta/1` with ephemeral key.
            let server =
                bind_quic_alpn_server(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)), None, IROH_DELTA_ALPN)
                    .expect("bind quic alpn server");
            assert_eq!(server.alpn(), IROH_DELTA_ALPN);
            assert_eq!(server.endpoint_id_hex().len(), 64);
            assert_eq!(server.iroh_uri(), format!("iroh://{}", server.endpoint_id_hex()));
            let server_addr = server.local_addr();
            let server_endpoint_id = server.endpoint_id();

            let server_task = tokio::spawn(async move {
                // Accept 1 valid stream, plus 2 rejected handshakes (wrong endpoint ID, wrong ALPN).
                let mut valid_served = 0usize;
                let mut handshake_rejections = 0usize;
                while valid_served < 1 || handshake_rejections < 2 {
                    match server.accept_bi().await {
                        Some(Ok((mut stream, _peer))) => {
                            let mut buf = [0u8; 16];
                            stream.read_exact(&mut buf).await.expect("server read");
                            assert_eq!(&buf, b"mantle-delta-req");
                            stream.write_all(b"mantle-delta-ack").await.expect("server write");
                            stream.flush().await.expect("server flush");
                            stream.finish_and_drain(Duration::from_secs(2)).await;
                            valid_served += 1;
                        }
                        Some(Err(_)) => {
                            handshake_rejections += 1;
                        }
                        None => break,
                    }
                }
                server.close().await;
                (valid_served, handshake_rejections)
            });

            // 1a. Valid Ed25519 endpoint ID + matching ALPN succeeds.
            let mut client =
                connect_quic_alpn_bi(server_addr, server_endpoint_id, IROH_DELTA_ALPN).await.expect("connect valid");
            client.write_all(b"mantle-delta-req").await.expect("client write");
            client.flush().await.expect("client flush");
            let mut reply = [0u8; 16];
            client.read_exact(&mut reply).await.expect("client read");
            assert_eq!(&reply, b"mantle-delta-ack");
            client.close_gracefully(0, b"done").await;

            // 1b. Wrong Ed25519 endpoint ID fails closed at TLS 1.3 handshake.
            let wrong_endpoint_id = SigningKey::from_bytes(&[0xee_u8; 32]).verifying_key().to_bytes();
            assert_ne!(wrong_endpoint_id, server_endpoint_id);
            let mitm_err = connect_quic_alpn_bi(server_addr, wrong_endpoint_id, IROH_DELTA_ALPN)
                .await
                .expect_err("wrong endpoint ID must fail closed at TLS 1.3 handshake");
            assert!(
                mitm_err.to_string().contains("quic-alpn-ed25519-handshake"),
                "unexpected wrong-endpoint error: {mitm_err}"
            );

            // 1c. Wrong ALPN (`/onix/mantle-cas/1` against `/onix/mantle-delta/1`) fails closed.
            let alpn_err = connect_quic_alpn_bi(server_addr, server_endpoint_id, IROH_CAS_ALPN)
                .await
                .expect_err("ALPN mismatch must fail closed at TLS 1.3 handshake");
            assert!(
                alpn_err.to_string().contains("quic-alpn-ed25519-handshake"),
                "unexpected wrong-alpn error: {alpn_err}"
            );

            let (valid_served, handshake_rejections) = server_task.await.expect("join server task");
            assert_eq!(valid_served, 1);
            assert_eq!(handshake_rejections, 2);

            // 2. Key-file persistence reproduces deterministic endpoint_id across restarts.
            let dir = tempfile::tempdir().expect("tempdir");
            let key_path = dir.path().join("delta-ed25519.key");
            let s1 = bind_quic_alpn_server_from_key_file(
                SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
                Some(&key_path),
                IROH_DELTA_ALPN,
            )
            .expect("bind s1");
            let id1 = s1.endpoint_id();
            s1.close().await;
            let s2 = bind_quic_alpn_server_from_key_file(
                SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
                Some(&key_path),
                IROH_DELTA_ALPN,
            )
            .expect("bind s2");
            assert_eq!(s2.endpoint_id(), id1);
            s2.close().await;

            // 3. Policy rejections: public IP and empty ALPN fail closed.
            let pub_err = bind_quic_alpn_server(
                SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(8, 8, 8, 8), 7782)),
                None,
                IROH_DELTA_ALPN,
            )
            .expect_err("public IP bind must fail closed");
            assert!(matches!(pub_err, CasServerError::Protocol(CasHttpError::NonTailscaleBind(_))));

            let empty_alpn_err =
                bind_quic_alpn_server(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)), None, "")
                    .expect_err("empty ALPN must fail closed");
            assert!(matches!(empty_alpn_err, CasServerError::Protocol(CasHttpError::TransportPolicyRejected(_))));
        });
    }

    #[test]
    fn quic_alpn_client_session_multiplexes_multiple_streams_over_single_ed25519_handshake() {
        use crunch_rust_cache_core::cas_http::IROH_DELTA_ALPN;
        use tokio::io::AsyncReadExt as _;
        use tokio::io::AsyncWriteExt as _;

        fn assert_stream_bounds<T: AsyncRead + AsyncWrite + Unpin + Send>() {}
        assert_stream_bounds::<QuicAlpnStream>();

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
        rt.block_on(async {
            let server =
                bind_quic_alpn_server(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)), None, IROH_DELTA_ALPN)
                    .expect("bind quic alpn server");
            let server_addr = server.local_addr();
            let server_endpoint_id = server.endpoint_id();

            let server_task = tokio::spawn(async move {
                let conn = server
                    .accept_connection()
                    .await
                    .expect("accept option")
                    .expect("accept authenticated quic connection");
                let mut streams_served = 0_u64;
                while let Some(mut stream) = conn.accept_bi().await.expect("accept next bi stream") {
                    let mut req = [0_u8; 8];
                    stream.read_exact(&mut req).await.expect("server read stream");
                    let mut resp = req;
                    for byte in &mut resp {
                        *byte ^= 0x5a;
                    }
                    stream.write_all(&resp).await.expect("server write stream");
                    stream.flush().await.expect("server flush stream");
                    stream.finish_send().expect("server finish stream");
                    streams_served += 1;
                }
                let accepted_connections = server.accepted_connections();
                server.close().await;
                (accepted_connections, streams_served)
            });

            // Establish ONE Ed25519-authenticated QUIC session and multiplex 4 streams sequentially.
            let session = connect_quic_alpn_session(server_addr, server_endpoint_id, IROH_DELTA_ALPN)
                .await
                .expect("connect quic alpn session");
            assert_eq!(session.handshake_count(), 1);
            assert_eq!(session.streams_opened(), 0);
            assert_eq!(session.alpn(), IROH_DELTA_ALPN);
            assert_eq!(session.endpoint_id(), server_endpoint_id);

            for idx in 0_u8..4 {
                let mut stream = session.open_bi().await.expect("open bi stream on existing session");
                let req = [idx, 0x10 + idx, 0x20 + idx, 0x30 + idx, 0x40, 0x50, 0x60, 0x70];
                stream.write_all(&req).await.expect("client write");
                stream.flush().await.expect("client flush");
                stream.finish_send().expect("client finish send");
                let mut resp = [0_u8; 8];
                stream.read_exact(&mut resp).await.expect("client read");
                let expected: [u8; 8] = req.map(|b| b ^ 0x5a);
                assert_eq!(resp, expected);
            }

            assert_eq!(session.handshake_count(), 1);
            assert_eq!(session.streams_opened(), 4);
            session.close_gracefully(0, b"batch-done").await;

            let (accepted_connections, streams_served) = server_task.await.expect("join server");
            assert_eq!(accepted_connections, 1);
            assert_eq!(streams_served, 4);

            // Wrong endpoint ID fails closed before any stream can open.
            let server2 =
                bind_quic_alpn_server(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)), None, IROH_DELTA_ALPN)
                    .expect("bind quic server 2");
            let server2_addr = server2.local_addr();
            let wrong_id = SigningKey::from_bytes(&[0xab_u8; 32]).verifying_key().to_bytes();
            assert_ne!(wrong_id, server2.endpoint_id());
            let reject_task = tokio::spawn(async move {
                let res = server2.accept_connection().await;
                let accepted = server2.accepted_connections();
                server2.close().await;
                (res.is_some_and(|r| r.is_err()), accepted)
            });
            let err = connect_quic_alpn_session(server2_addr, wrong_id, IROH_DELTA_ALPN)
                .await
                .expect_err("wrong endpoint ID must fail closed at TLS 1.3 handshake");
            assert!(err.to_string().contains("quic-alpn-ed25519-handshake"), "unexpected error: {err}");
            let (server_saw_err, accepted) = reject_task.await.expect("join reject server");
            assert!(server_saw_err);
            assert_eq!(accepted, 0);
        });
    }

    #[test]
    fn quic_alpn_client_session_and_connection_multiplex_four_concurrent_streams_over_single_handshake() {
        use crunch_rust_cache_core::cas_http::IROH_DELTA_ALPN;
        use tokio::io::AsyncReadExt as _;
        use tokio::io::AsyncWriteExt as _;
        use tokio::sync::Barrier;
        use tokio::sync::Semaphore;
        use tokio::task::JoinSet;

        const CONCURRENT_STREAMS: usize = 4;

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
        rt.block_on(async {
            let server =
                bind_quic_alpn_server(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)), None, IROH_DELTA_ALPN)
                    .expect("bind quic alpn server");
            let server_addr = server.local_addr();
            let server_endpoint_id = server.endpoint_id();

            let server_task = tokio::spawn(async move {
                let conn = server
                    .accept_connection()
                    .await
                    .expect("accept option")
                    .expect("accept authenticated quic connection");
                let barrier = Arc::new(Barrier::new(CONCURRENT_STREAMS));
                let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_STREAMS_PER_QUIC_CONN));
                let mut in_flight: JoinSet<u8> = JoinSet::new();
                let mut streams_served = 0_u64;

                while let Some(mut stream) = conn.accept_bi().await.expect("accept concurrent bi stream") {
                    let permit = Arc::clone(&semaphore).acquire_owned().await.expect("acquire stream permit");
                    let stream_barrier = Arc::clone(&barrier);
                    in_flight.spawn(async move {
                        let _permit = permit;
                        let mut req = [0_u8; 8];
                        stream.read_exact(&mut req).await.expect("server read concurrent stream");
                        // All 4 streams MUST be simultaneously open and active on this single QUIC
                        // connection to pass the barrier (proves true concurrent multiplexing).
                        let _ = stream_barrier.wait().await;
                        let resp: [u8; 8] = req.map(|byte| byte ^ 0xa5);
                        stream.write_all(&resp).await.expect("server write concurrent stream");
                        stream.flush().await.expect("server flush concurrent stream");
                        stream.finish_send().expect("server finish concurrent stream");
                        req[0]
                    });
                }

                while let Some(res) = in_flight.join_next().await {
                    let _idx = res.expect("server stream task succeeded");
                    streams_served = streams_served.saturating_add(1);
                }
                let accepted_connections = server.accepted_connections();
                server.close().await;
                (accepted_connections, streams_served)
            });

            let session = Arc::new(
                connect_quic_alpn_session(server_addr, server_endpoint_id, IROH_DELTA_ALPN)
                    .await
                    .expect("connect quic alpn session"),
            );
            assert_eq!(session.handshake_count(), 1);
            assert_eq!(session.streams_opened(), 0);

            let mut client_tasks: JoinSet<(u8, [u8; 8], [u8; 8])> = JoinSet::new();
            for idx in 0_u8..(CONCURRENT_STREAMS as u8) {
                let task_session = Arc::clone(&session);
                client_tasks.spawn(async move {
                    let mut stream = task_session.open_bi().await.expect("concurrent open_bi on shared session");
                    let req = [idx, 0x10 + idx, 0x20 + idx, 0x30 + idx, 0x41, 0x52, 0x63, 0x74];
                    stream.write_all(&req).await.expect("client concurrent write");
                    stream.flush().await.expect("client concurrent flush");
                    stream.finish_send().expect("client concurrent finish send");
                    let mut resp = [0_u8; 8];
                    stream.read_exact(&mut resp).await.expect("client concurrent read");
                    (idx, req, resp)
                });
            }

            let mut seen = [false; CONCURRENT_STREAMS];
            let completed = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(joined) = client_tasks.join_next().await {
                    let (idx, req, resp) = joined.expect("client task panicked");
                    let expected: [u8; 8] = req.map(|byte| byte ^ 0xa5);
                    assert_eq!(resp, expected);
                    seen[usize::from(idx)] = true;
                }
            })
            .await;
            assert!(completed.is_ok(), "4 concurrent QUIC streams timed out (head-of-line blocked!)");
            assert!(seen.iter().all(|&done| done));

            assert_eq!(session.handshake_count(), 1);
            assert_eq!(session.streams_opened(), CONCURRENT_STREAMS as u64);
            session.close_and_wait_idle(0, b"concurrent-batch-done").await;

            let (accepted_connections, streams_served) = server_task.await.expect("join server");
            assert_eq!(accepted_connections, 1);
            assert_eq!(streams_served, CONCURRENT_STREAMS as u64);
        });
    }

    #[test]
    fn unreachable_peer_trips_cooldown_and_skips_in_under_10ms() {
        let bounded = BoundedPeerConnectTimeout::parse_millis(150).expect("valid bounded timeout");
        let client = CasIrohClient::with_bounded_timeout(bounded).expect("create bounded iroh client");
        assert_eq!(client.timeout(), Duration::from_millis(150));

        // Bind a UDP socket on loopback that never runs QUIC so packets are silently dropped
        // (blackhole) until the bounded timeout expires, then drop it only after the test finishes.
        let blackhole = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind blackhole udp");
        let blackhole_addr = blackhole.local_addr().expect("blackhole local addr");

        let peer_key = SigningKey::from_bytes(&[0x77_u8; 32]);
        let peer_id = peer_key.verifying_key().to_bytes();
        client.register_peer(peer_id, blackhole_addr).expect("register blackhole peer");
        assert!(!client.peer_in_cooldown(&peer_id));

        let object_id = CasObjectId::from_bytes(b"cooldown-circuit-breaker-probe");

        // First call times out at ~150ms and trips the 30-second cooldown circuit breaker.
        let first_err = client
            .get_object(&peer_id, IROH_CAS_ALPN, &object_id)
            .expect_err("blackhole peer must fail with timeout/connect error");
        assert!(
            CasIrohClient::is_connect_or_timeout_error(&first_err),
            "expected timeout/connect error, got {first_err:?}"
        );
        assert!(client.peer_in_cooldown(&peer_id), "offline peer must enter 30s cooldown");

        // Second call must short-circuit in <10ms without waiting on QUIC handshake.
        let start = Instant::now();
        let second_err =
            client.get_object(&peer_id, IROH_CAS_ALPN, &object_id).expect_err("tripped peer must short-circuit");
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(10),
            "tripped offline peer must be skipped in <10ms, took {elapsed:?}"
        );
        assert!(
            second_err.to_string().contains("iroh-peer-circuit-open"),
            "expected circuit-open error, got {second_err}"
        );
        drop(blackhole);
    }

    #[test]
    fn default_iroh_client_uses_bounded_1500ms_timeout() {
        let default_bounded = BoundedPeerConnectTimeout::canonical_default();
        assert_eq!(default_bounded.as_duration(), Duration::from_millis(1_500));
        let client = CasIrohClient::with_bounded_timeout(default_bounded).expect("create client");
        assert_eq!(client.timeout(), Duration::from_millis(1_500));
    }

    #[test]
    fn load_or_generate_iroh_signing_key_is_atomic_0600_idempotent_and_race_safe() {
        let temp = tempfile::tempdir().expect("tempdir");
        let key_dir = temp.path().join("cas");
        let key_path = key_dir.join("iroh-secret.key");

        // 1. Fresh creation writes 64-hex + '\n' atomically with 0600 mode and no leftover temp files.
        let first = load_or_generate_iroh_signing_key(Some(&key_path)).expect("generate key");
        let raw = fs::read_to_string(&key_path).expect("read persisted key");
        assert_eq!(raw.len(), 65, "expected 64 lowercase hex chars + newline");
        assert!(raw.ends_with('\n'));
        assert_eq!(raw.trim(), data_encoding::HEXLOWER.encode(&first.to_bytes()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key_path).expect("stat key").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "iroh-secret.key must be persisted with mode 0600");
        }
        let dir_entries: Vec<String> = fs::read_dir(&key_dir)
            .expect("read key dir")
            .map(|entry| entry.expect("dir entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(dir_entries, vec!["iroh-secret.key".to_string()], "no temp files may remain");

        // 2. Idempotent re-read returns the exact same key bytes without modifying the file.
        let second = load_or_generate_iroh_signing_key(Some(&key_path)).expect("reload key");
        assert_eq!(second.to_bytes(), first.to_bytes());

        // 3. Concurrent writers racing on a fresh path never clobber or produce a partial file, and all
        //    callers converge on the exact same winning key.
        let race_dir = temp.path().join("race-cas");
        fs::create_dir_all(&race_dir).expect("mkdir race dir");
        let race_path = Arc::new(race_dir.join("iroh-secret.key"));
        const WORKERS: usize = 8;
        let barrier = Arc::new(std::sync::Barrier::new(WORKERS));
        let mut handles = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let path = Arc::clone(&race_path);
            let gate = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                gate.wait();
                load_or_generate_iroh_signing_key(Some(path.as_path())).expect("concurrent keygen").to_bytes()
            }));
        }
        let results: Vec<[u8; IROH_ENDPOINT_ID_BYTES]> =
            handles.into_iter().map(|h| h.join().expect("join keygen worker")).collect();
        let winning = results[0];
        for (idx, observed) in results.iter().enumerate() {
            assert_eq!(observed, &winning, "worker {idx} diverged from winning persisted key");
        }
        let persisted = load_or_generate_iroh_signing_key(Some(race_path.as_path())).expect("re-read race key");
        assert_eq!(persisted.to_bytes(), winning);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(race_path.as_path()).expect("stat race key").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let race_entries: Vec<String> = fs::read_dir(&race_dir)
            .expect("read race dir")
            .map(|entry| entry.expect("dir entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(race_entries, vec!["iroh-secret.key".to_string()], "no race temp files may remain");
    }
}
