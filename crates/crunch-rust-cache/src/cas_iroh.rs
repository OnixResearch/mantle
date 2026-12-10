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
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

use crunch_rust_cache_core::cas_http::CAS_HEALTH_PATH;
use crunch_rust_cache_core::cas_http::CAS_METRICS_PATH;
use crunch_rust_cache_core::cas_http::CasHttpError;
use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::CasRequest;
use crunch_rust_cache_core::cas_http::CasTransportMode;
use crunch_rust_cache_core::cas_http::IROH_CAS_ALPN;
use crunch_rust_cache_core::cas_http::IROH_ENDPOINT_ID_BYTES;
use crunch_rust_cache_core::cas_http::IROH_URI_SCHEME;
use crunch_rust_cache_core::cas_http::MAX_CAS_OBJECT_BYTES;
use crunch_rust_cache_core::cas_http::MAX_HTTP_REQUEST_LINE_BYTES;
use crunch_rust_cache_core::cas_http::parse_cas_request_line;
use crunch_rust_cache_core::cas_http::resolve_iroh_peer_endpoints;
use crunch_rust_cache_core::cas_http::validate_iroh_cas_bind_addr;
use crunch_rust_cache_core::cas_http::validate_payload_size;
use crunch_rust_cache_core::cas_http::verify_object_digest;
use crunch_rust_cache_core::fleet_peers::FleetCasPeerManifest;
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
use tokio::sync::oneshot;

use crate::cas_server::CasDirectoryStore;
use crate::cas_server::CasHealthStatus;
use crate::cas_server::CasMetrics;
use crate::cas_server::CasServerError;
use crate::cas_server::ErrorBody;
use crate::cas_server::StoredBody;
use crate::cas_server::map_error_status;

const DEFAULT_IROH_TIMEOUT: Duration = Duration::from_secs(10);
const IROH_SNI_HOST: &str = "mantle-iroh.local";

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
}

const MAX_IROH_KEY_FILE_BYTES: usize = 256;

/// Load a persisted Ed25519 signing key (32 raw bytes or 64 lowercase hex chars) from `path`,
/// or generate a fresh CSPRNG key from `/dev/urandom` (persisting with `0600` perms if `path` is
/// `Some`).
pub fn load_or_generate_iroh_signing_key(path: Option<&std::path::Path>) -> Result<SigningKey, CasServerError> {
    if let Some(key_path) = path
        && key_path.exists()
    {
        let raw = std::fs::read(key_path).map_err(|source| CasServerError::Io {
            context: format!("read-iroh-signing-key:{}", key_path.display()),
            source,
        })?;
        if raw.len() > MAX_IROH_KEY_FILE_BYTES {
            return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                "iroh-signing-key-too-large".to_string(),
            )));
        }
        if raw.len() == IROH_ENDPOINT_ID_BYTES {
            let mut bytes = [0_u8; IROH_ENDPOINT_ID_BYTES];
            bytes.copy_from_slice(&raw);
            return Ok(SigningKey::from_bytes(&bytes));
        }
        let text = std::str::from_utf8(&raw)
            .map_err(|_| {
                CasServerError::Protocol(CasHttpError::MalformedRequest("iroh-signing-key-non-utf8".to_string()))
            })?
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
        return Ok(SigningKey::from_bytes(&bytes));
    }

    let mut seed = [0_u8; IROH_ENDPOINT_ID_BYTES];
    {
        use std::io::Read;
        let mut rng = std::fs::File::open("/dev/urandom").map_err(|source| CasServerError::Io {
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
        if let Some(parent) = key_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|source| CasServerError::Io {
                context: format!("create-iroh-key-dir:{}", parent.display()),
                source,
            })?;
        }
        let encoded = format!("{}\n", data_encoding::HEXLOWER.encode(&seed));
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(key_path)
                .map_err(|source| CasServerError::Io {
                    context: format!("persist-iroh-signing-key:{}", key_path.display()),
                    source,
                })?;
            file.write_all(encoded.as_bytes()).map_err(|source| CasServerError::Io {
                context: format!("write-iroh-signing-key:{}", key_path.display()),
                source,
            })?;
            file.sync_all().map_err(|source| CasServerError::Io {
                context: format!("sync-iroh-signing-key:{}", key_path.display()),
                source,
            })?;
        }
    }
    Ok(key)
}

/// QUIC/TLS 1.3 CAS server authenticated by an Ed25519 identity over ALPN `/onix/mantle-cas/1`.
pub struct CasIrohServer {
    bind_addr: SocketAddrV4,
    endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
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
        let server_config = build_quinn_server_config(signing_key)?;
        Ok(Self {
            bind_addr,
            endpoint_id,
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
                                tokio::spawn(async move {
                                    if let Ok(connection) = incoming.await {
                                        handle_quic_connection(connection, conn_store, conn_metrics).await;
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

/// Real QUIC/TLS 1.3 CAS client authenticating peers by 32-byte Ed25519 endpoint ID
/// over ALPN `/onix/mantle-cas/1`.
pub struct CasIrohClient {
    timeout: Duration,
    peers: RwLock<BTreeMap<[u8; IROH_ENDPOINT_ID_BYTES], SocketAddrV4>>,
    runtime: tokio::runtime::Runtime,
}

impl fmt::Debug for CasIrohClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let peer_count = self.peers.read().map(|map| map.len()).unwrap_or(0);
        f.debug_struct("CasIrohClient")
            .field("timeout", &self.timeout)
            .field("peer_count", &peer_count)
            .finish()
    }
}

impl CasIrohClient {
    /// Create a new QUIC CAS client with the given connect and I/O timeout.
    pub fn new(timeout: Duration) -> Result<Self, CasServerError> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|source| {
            CasServerError::Io {
                context: "create-iroh-client-runtime".to_string(),
                source,
            }
        })?;
        Ok(Self {
            timeout,
            peers: RwLock::new(BTreeMap::new()),
            runtime,
        })
    }

    /// Create a new QUIC CAS client with the default 10-second timeout.
    pub fn with_default_timeout() -> Result<Self, CasServerError> {
        Self::new(DEFAULT_IROH_TIMEOUT)
    }

    /// Register a peer's 32-byte Ed25519 endpoint ID and private LAN / Tailscale / loopback
    /// UDP socket address.
    pub fn register_peer(
        &self,
        endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
        addr: SocketAddr,
    ) -> Result<(), CasServerError> {
        let validated = validate_iroh_cas_bind_addr(addr)?;
        let mut guard = self.peers.write().map_err(|_| CasServerError::Io {
            context: "iroh-peer-map-lock-poisoned".to_string(),
            source: std::io::Error::other("peer map lock poisoned"),
        })?;
        guard.insert(endpoint_id, validated);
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
        let client_config = build_quinn_client_config(*endpoint_id, alpn)?;
        let timeout = self.timeout;
        let request_line = format!("{method} {path} HTTP/1.1\r\n");
        let payload = body.to_vec();

        self.runtime.block_on(async move {
            tokio::time::timeout(timeout, async move {
                let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
                let mut endpoint = Endpoint::client(bind_addr).map_err(|source| CasServerError::Io {
                    context: "bind-iroh-client-udp".to_string(),
                    source,
                })?;
                endpoint.set_default_client_config(client_config);

                let connecting =
                    endpoint.connect(SocketAddr::V4(peer_addr), IROH_SNI_HOST).map_err(|err| CasServerError::Io {
                        context: format!("iroh-quic-connect-init:{peer_addr}"),
                        source: std::io::Error::other(err.to_string()),
                    })?;
                let connection = connecting.await.map_err(|err| CasServerError::Io {
                    context: format!("iroh-quic-handshake:{peer_addr}"),
                    source: std::io::Error::new(std::io::ErrorKind::ConnectionRefused, err.to_string()),
                })?;

                let (mut send, mut recv) = connection.open_bi().await.map_err(|err| CasServerError::Io {
                    context: format!("iroh-quic-open-bi:{peer_addr}"),
                    source: std::io::Error::other(err.to_string()),
                })?;

                write_framed_request(&mut send, request_line.as_bytes(), &payload).await?;
                let response = read_framed_response(&mut recv).await?;

                connection.close(0u32.into(), b"done");
                endpoint.wait_idle().await;
                Ok(response)
            })
            .await
            .map_err(|_| CasServerError::Io {
                context: format!("iroh-quic-timeout:{peer_addr}"),
                source: std::io::Error::new(std::io::ErrorKind::TimedOut, "iroh quic request timed out"),
            })?
        })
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

async fn handle_quic_connection(connection: quinn::Connection, store: CasDirectoryStore, metrics: Arc<CasMetrics>) {
    while let Ok((mut send, mut recv)) = connection.accept_bi().await {
        let stream_store = store.clone();
        let stream_metrics = Arc::clone(&metrics);
        tokio::spawn(async move {
            let (status, body) = process_quic_stream(&mut recv, &stream_store, &stream_metrics).await;
            let _ = write_framed_response(&mut send, status, &body).await;
        });
    }
}

async fn process_quic_stream(
    recv: &mut quinn::RecvStream,
    store: &CasDirectoryStore,
    metrics: &CasMetrics,
) -> (u16, Vec<u8>) {
    let (request_line, payload) = match read_framed_request(recv).await {
        Ok(parsed) => parsed,
        Err(CasServerError::Protocol(err)) => return encode_error_response(&err),
        Err(err) => return encode_internal_error(&err.to_string()),
    };

    let request = match parse_cas_request_line(&request_line) {
        Ok(req) => req,
        Err(err) => return encode_error_response(&err),
    };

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
            match store.put(&id, &payload) {
                Ok(()) => {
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

/// Format a 32-byte Ed25519 endpoint ID as `iroh://<64-lowercase-hex>`.
#[must_use]
pub fn format_iroh_uri(endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(IROH_URI_SCHEME.len() + IROH_ENDPOINT_ID_BYTES * 2);
    out.push_str(IROH_URI_SCHEME);
    for &byte in endpoint_id {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn build_quinn_server_config(signing_key: &SigningKey) -> Result<quinn::ServerConfig, CasServerError> {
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
    tls_config.alpn_protocols = vec![IROH_CAS_ALPN.as_bytes().to_vec()];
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
    Ok(quinn::ClientConfig::new(Arc::new(quic_crypto)))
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
