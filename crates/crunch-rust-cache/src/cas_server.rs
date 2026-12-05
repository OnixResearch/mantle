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
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

use crunch_rust_cache_core::cas_http::CAS_HEALTH_PATH;
use crunch_rust_cache_core::cas_http::CasHttpError;
use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::CasPeerLookupPlan;
use crunch_rust_cache_core::cas_http::CasRequest;
use crunch_rust_cache_core::cas_http::MAX_CAS_OBJECT_BYTES;
use crunch_rust_cache_core::cas_http::MAX_HTTP_HEADER_BYTES;
use crunch_rust_cache_core::cas_http::parse_cas_request_line;
use crunch_rust_cache_core::cas_http::parse_peer_http_endpoint;
use crunch_rust_cache_core::cas_http::validate_cas_bind_addr;
use crunch_rust_cache_core::cas_http::validate_payload_size;
use crunch_rust_cache_core::cas_http::verify_object_digest;
use serde::Deserialize;
use serde::Serialize;
use tempfile::NamedTempFile;
use thiserror::Error;

const OBJECTS_SUBDIR: &str = "objects";
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_WAKE_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_ERROR_BODY_BYTES: usize = 4_096;
const HEADER_TERMINATOR: &[u8] = b"\r\n\r\n";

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
struct ErrorBody {
    error: String,
    detail: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct HealthBody {
    status: &'static str,
    service: &'static str,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredBody {
    status: &'static str,
    id: String,
    bytes: usize,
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
        temp.persist(&target_path).map_err(|error| CasServerError::Io {
            context: format!("persist-cas-object:{}", target_path.display()),
            source: error.error,
        })?;

        assert!(target_path.is_file());
        Ok(())
    }
}

/// Tailscale-only HTTP/1.1 CAS server.
pub struct CasHttpServer {
    listener: TcpListener,
    local_addr: SocketAddrV4,
    store: CasDirectoryStore,
}

impl CasHttpServer {
    /// Validate `addr` against Tailscale CGNAT/loopback policy and bind the TCP listener.
    ///
    /// Fails closed with `CasHttpError::NonTailscaleBind` BEFORE creating a socket
    /// if `addr` is `0.0.0.0`, a public IP, a LAN IP, or IPv6.
    pub fn bind(addr: SocketAddr, store_root: PathBuf) -> Result<Self, CasServerError> {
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
        })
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

    /// Accept and handle a single HTTP/1.1 connection.
    pub fn serve_one(&self) -> Result<(), CasServerError> {
        let (stream, _) = self.listener.accept().map_err(|source| CasServerError::Io {
            context: "accept-cas-connection".to_string(),
            source,
        })?;
        handle_connection(stream, &self.store)
    }

    /// Spawn the server accept loop on a dedicated background thread.
    pub fn spawn(self) -> Result<CasServerHandle, CasServerError> {
        let local_addr = self.local_addr;
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_worker = Arc::clone(&shutdown);
        let listener = self.listener;
        let store = self.store;

        let join = thread::Builder::new()
            .name("mantle-cas-http".to_string())
            .spawn(move || {
                while !shutdown_worker.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if shutdown_worker.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = handle_connection(stream, &store);
                        }
                        Err(_) => {
                            if shutdown_worker.load(Ordering::Acquire) {
                                break;
                            }
                        }
                    }
                }
            })
            .map_err(|source| CasServerError::Io {
                context: "spawn-cas-http-thread".to_string(),
                source,
            })?;

        Ok(CasServerHandle {
            local_addr,
            shutdown,
            join: Some(join),
        })
    }
}

/// Handle to a running background `CasHttpServer`. Shuts down cleanly on drop.
pub struct CasServerHandle {
    local_addr: SocketAddrV4,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl CasServerHandle {
    /// Return the bound IPv4 socket address of the running server.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddrV4 {
        self.local_addr
    }

    /// Signal shutdown, wake the accept loop, and join the server thread.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&SocketAddr::V4(self.local_addr), SHUTDOWN_WAKE_TIMEOUT);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CasServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Thin HTTP/1.1 CAS client enforcing Tailscale-only peer addresses,
/// `MAX_CAS_OBJECT_BYTES`, and fail-closed BLAKE3 digest verification.
#[derive(Debug, Clone)]
pub struct CasHttpClient {
    timeout: Duration,
}

impl Default for CasHttpClient {
    fn default() -> Self {
        Self::new(DEFAULT_IO_TIMEOUT)
    }
}

impl CasHttpClient {
    /// Create a new CAS HTTP client with the given connect and I/O timeout.
    #[must_use]
    pub const fn new(timeout: Duration) -> Self {
        Self { timeout }
    }

    /// Check `GET /v1/cas/health` on a Tailscale/loopback CAS peer.
    pub fn health(&self, addr: SocketAddr) -> Result<(), CasServerError> {
        let validated = validate_cas_bind_addr(addr)?;
        let (status, body) = self.send_request(validated, "GET", CAS_HEALTH_PATH, &[])?;
        if status == 200 {
            return Ok(());
        }
        Err(map_error_status(status, &body))
    }

    /// Store an object via `PUT /v1/cas/objects/<id>`.
    ///
    /// Validates the peer address and payload size locally, then sends the
    /// payload to the server (which enforces BLAKE3 verification and returns
    /// `400 DigestMismatch` on any mismatch).
    pub fn put_object(
        &self,
        addr: SocketAddr,
        id: &CasObjectId,
        bytes: &[u8],
    ) -> Result<(), CasServerError> {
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
    pub fn get_object(
        &self,
        addr: SocketAddr,
        id: &CasObjectId,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        self.get_object_with_prefix(addr, "", id)
    }

    /// Execute an ordered read-through lookup across `plan.targets`.
    ///
    /// Checks `local_store` first when provided. On a remote hit, verifies the
    /// BLAKE3 digest and populates `local_store` (if provided) before returning.
    pub fn fetch_through_plan(
        &self,
        plan: &CasPeerLookupPlan,
        local_store: Option<&CasDirectoryStore>,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
        if let Some(store) = local_store
            && let Some(local_bytes) = store.get(&plan.object_id)?
        {
            return Ok(Some(local_bytes));
        }

        for target in &plan.targets {
            let Ok((peer_addr, prefix)) = parse_peer_http_endpoint(&target.cache_endpoint) else {
                continue;
            };
            match self.get_object_with_prefix(SocketAddr::V4(peer_addr), &prefix, &plan.object_id) {
                Ok(Some(bytes)) => {
                    if let Some(store) = local_store {
                        store.put(&plan.object_id, &bytes)?;
                    }
                    return Ok(Some(bytes));
                }
                Ok(None) => continue,
                Err(CasServerError::Io { .. }) => continue,
                Err(error) => return Err(error),
            }
        }

        Ok(None)
    }

    fn get_object_with_prefix(
        &self,
        addr: SocketAddr,
        prefix: &str,
        id: &CasObjectId,
    ) -> Result<Option<Vec<u8>>, CasServerError> {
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

    fn send_request(
        &self,
        addr: SocketAddrV4,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), CasServerError> {
        let mut stream =
            TcpStream::connect_timeout(&SocketAddr::V4(addr), self.timeout).map_err(|source| {
                CasServerError::Io {
                    context: format!("connect-cas-peer:{addr}"),
                    source,
                }
            })?;
        configure_stream_timeouts(&stream, self.timeout)?;

        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).map_err(|source| CasServerError::Io {
            context: format!("write-cas-request-head:{addr}"),
            source,
        })?;
        if !body.is_empty() {
            stream.write_all(body).map_err(|source| CasServerError::Io {
                context: format!("write-cas-request-body:{addr}"),
                source,
            })?;
        }
        stream.flush().map_err(|source| CasServerError::Io {
            context: format!("flush-cas-request:{addr}"),
            source,
        })?;

        read_http_response(&mut stream)
    }
}

fn handle_connection(mut stream: TcpStream, store: &CasDirectoryStore) -> Result<(), CasServerError> {
    configure_stream_timeouts(&stream, DEFAULT_IO_TIMEOUT)?;

    let (head_bytes, body_prefix) = match read_http_head(&mut stream) {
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

    let content_length = match parse_content_length(lines) {
        Ok(len) => len,
        Err(error) => {
            write_error_response(&mut stream, &error)?;
            return Ok(());
        }
    };

    match request {
        CasRequest::Health => {
            let body = serde_json::to_vec(&HealthBody {
                status: "ok",
                service: "mantle-cas-http",
            })
            .unwrap_or_default();
            write_http_response(&mut stream, 200, "OK", "application/json", &body)
        }
        CasRequest::GetObject(id) => match store.get(&id) {
            Ok(Some(bytes)) => {
                write_http_response(&mut stream, 200, "OK", "application/octet-stream", &bytes)
            }
            Ok(None) => write_error_response(&mut stream, &CasHttpError::NotFound(id.to_string())),
            Err(CasServerError::Protocol(error)) => write_error_response(&mut stream, &error),
            Err(error) => write_internal_error(&mut stream, &error.to_string()),
        },
        CasRequest::PutObject(id) => {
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
            let body = match read_exact_body(&mut stream, body_prefix, expected_len) {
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
                Err(CasServerError::Protocol(error)) => write_error_response(&mut stream, &error),
                Err(error) => write_internal_error(&mut stream, &error.to_string()),
            }
        }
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

fn read_http_head(stream: &mut TcpStream) -> Result<(Vec<u8>, Vec<u8>), CasServerError> {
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
            return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                "http-headers-too-large".to_string(),
            )));
        }
        let read = stream.read(&mut chunk).map_err(|source| CasServerError::Io {
            context: "read-http-head".to_string(),
            source,
        })?;
        if read == 0 {
            return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
                "unexpected-eof-in-headers".to_string(),
            )));
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn find_header_terminator(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(HEADER_TERMINATOR.len())
        .position(|window| window == HEADER_TERMINATOR)
}

fn parse_content_length<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> Result<Option<usize>, CasHttpError> {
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
                return Err(CasHttpError::MalformedRequest(
                    "conflicting-content-length".to_string(),
                ));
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
) -> Result<Vec<u8>, CasServerError> {
    validate_payload_size(expected_len)?;
    if prefix.len() > expected_len {
        return Err(CasServerError::Protocol(CasHttpError::MalformedRequest(
            "body-exceeds-content-length".to_string(),
        )));
    }
    let remaining = expected_len - prefix.len();
    if remaining > 0 {
        let start = prefix.len();
        prefix.resize(expected_len, 0);
        stream.read_exact(&mut prefix[start..]).map_err(|source| CasServerError::Io {
            context: "read-http-body".to_string(),
            source,
        })?;
    }
    assert_eq!(prefix.len(), expected_len);
    Ok(prefix)
}

fn read_http_response(stream: &mut TcpStream) -> Result<(u16, Vec<u8>), CasServerError> {
    let (head_bytes, body_prefix) = read_http_head(stream)?;
    let head_str = std::str::from_utf8(&head_bytes).map_err(|_| {
        CasServerError::Protocol(CasHttpError::MalformedRequest("non-utf8-response-head".to_string()))
    })?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().ok_or_else(|| {
        CasServerError::Protocol(CasHttpError::MalformedRequest("empty-response".to_string()))
    })?;
    let status = parse_status_code(status_line)?;
    let content_length = parse_content_length(lines)?;

    let body = if let Some(expected_len) = content_length {
        read_exact_body(stream, body_prefix, expected_len)?
    } else {
        let max_bytes = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
        let mut rest = body_prefix;
        stream
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut rest)
            .map_err(|source| CasServerError::Io {
                context: "read-http-response-body".to_string(),
                source,
            })?;
        validate_payload_size(rest.len())?;
        rest
    };

    Ok((status, body))
}

fn parse_status_code(status_line: &str) -> Result<u16, CasHttpError> {
    let mut parts = status_line.split(' ');
    let version = parts
        .next()
        .ok_or_else(|| CasHttpError::MalformedRequest("missing-response-version".to_string()))?;
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(CasHttpError::MalformedRequest(format!(
            "unsupported-response-version:{version}"
        )));
    }
    let code_str = parts
        .next()
        .ok_or_else(|| CasHttpError::MalformedRequest("missing-status-code".to_string()))?;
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
    write_http_response(
        stream,
        error.status_code(),
        error.reason_phrase(),
        "application/json",
        &body,
    )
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

fn map_error_status(status: u16, body: &[u8]) -> CasServerError {
    let bounded = &body[..body.len().min(MAX_ERROR_BODY_BYTES)];
    if let Ok(parsed) = serde_json::from_slice::<ErrorBody>(bounded) {
        let mapped = match parsed.error.as_str() {
            "digest-mismatch" => Some(CasHttpError::DigestMismatch {
                expected: parsed.detail.clone(),
                actual: "remote-rejected".to_string(),
            }),
            "invalid-object-id" => Some(CasHttpError::InvalidObjectId(parsed.detail)),
            "payload-too-large" => Some(CasHttpError::PayloadTooLarge {
                size: MAX_CAS_OBJECT_BYTES.saturating_add(1),
                max: MAX_CAS_OBJECT_BYTES,
            }),
            "non-tailscale-bind" => Some(CasHttpError::NonTailscaleBind(parsed.detail)),
            "method-not-allowed" => Some(CasHttpError::MethodNotAllowed(parsed.detail)),
            "not-found" => Some(CasHttpError::NotFound(parsed.detail)),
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
        let server = CasHttpServer::bind(bind_addr, store_dir.path().to_path_buf())
            .expect("bind loopback CAS server");
        let handle = server.spawn().expect("spawn CAS server");
        let addr = SocketAddr::V4(handle.local_addr());
        let client = CasHttpClient::default();

        // 1. Health check succeeds.
        client.health(addr).expect("health endpoint must return 200 OK");

        // 2. PUT valid object -> GET returns exact bytes and sharded layout exists.
        let payload = b"mantle-p3-cas-http-loopback-object-payload";
        let id = CasObjectId::from_bytes(payload);
        client.put_object(addr, &id, payload).expect("PUT valid object");

        let expected_path = store_dir
            .path()
            .join("objects")
            .join(id.shard_prefix())
            .join(id.as_str());
        assert!(expected_path.is_file(), "object must be stored at <store>/objects/<aa>/<64-hex>");

        let fetched = client
            .get_object(addr, &id)
            .expect("GET existing object")
            .expect("object must be present");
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
        let tampered_path = store_dir
            .path()
            .join("objects")
            .join(tampered_id.shard_prefix())
            .join(tampered_id.as_str());
        assert!(!tampered_path.exists(), "tampered object must never be persisted");

        // 4. Missing object returns 404 (Ok(None)).
        let missing_id = CasObjectId::from_bytes(b"definitely-not-stored");
        let missing = client
            .get_object(addr, &missing_id)
            .expect("GET missing object must return Ok(None) on 404");
        assert_eq!(missing, None);

        handle.shutdown();
    }

    #[test]
    fn public_bind_rejected_fail_closed_before_socket_bind() {
        let store_dir = TempDir::new().expect("create temp store dir");
        for bad in ["0.0.0.0:7780", "8.8.8.8:7780", "192.168.1.5:7780", "[::]:7780"] {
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
    fn on_disk_corruption_fails_closed_on_get() {
        let store_dir = TempDir::new().expect("create temp store dir");
        let bind_addr = SocketAddr::from_str("127.0.0.1:0").expect("parse loopback");
        let server = CasHttpServer::bind(bind_addr, store_dir.path().to_path_buf())
            .expect("bind loopback CAS server");
        let object_path = server.store().object_path(&CasObjectId::from_bytes(b"clean-bytes"));
        let handle = server.spawn().expect("spawn CAS server");
        let addr = SocketAddr::V4(handle.local_addr());
        let client = CasHttpClient::default();

        let payload = b"clean-bytes";
        let id = CasObjectId::from_bytes(payload);
        client.put_object(addr, &id, payload).expect("PUT clean object");

        // Flip 1 byte directly on disk to simulate storage corruption.
        fs::write(&object_path, b"corrupt-byt").expect("corrupt stored object");

        let err = client
            .get_object(addr, &id)
            .expect_err("corrupted on-disk object must fail closed on GET");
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
        client
            .put_object(SocketAddr::V4(server_b.local_addr()), &id, payload)
            .expect("seed peer b");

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
                },
                FleetCasPeer {
                    host: "peer-a".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: format!("http://{}", server_a.local_addr()),
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                },
                FleetCasPeer {
                    host: "peer-b".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: format!("http://{}", server_b.local_addr()),
                    role: "builder".to_string(),
                    capabilities: vec!["cas-read".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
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
}
