//! Native Harmonia-compatible Nix HTTP/1.1 binary cache server.
//!
//! Serves Nix binary cache endpoints directly out of Mantle's [`StoreHandle`]
//! (castore + PathInfo DB + optional build logs + optional CA realisations)
//! over [`tokio::net::TcpListener`] with zero additional HTTP framework
//! dependencies.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_compression::tokio::bufread::BzDecoder;
use async_compression::tokio::bufread::GzipDecoder;
use async_compression::tokio::bufread::XzDecoder;
use async_compression::tokio::bufread::ZstdDecoder;
use futures::StreamExt;
use nix_compat::narinfo::NarInfo;
use nix_compat::narinfo::SigningKey;
use nix_compat::nixbase32;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::StorePathRef;
use serde::Serialize;
use sha2::Digest as _;
use sha2::Sha256;
use snix_store::nar::ingest_nar_and_hash;
use snix_store::path_info::PathInfo;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::sync::watch;

use crate::Error;
use crate::StoreHandle;
use crate::StoreMutationGuard;

/// Default binary cache priority advertised in `/nix-cache-info`.
pub const DEFAULT_NIX_CACHE_PRIORITY: u32 = 30;
/// Default zstd compression level for served NARs.
pub const DEFAULT_ZSTD_LEVEL: i32 = 3;

const MAX_CONCURRENT_CONNECTIONS: usize = 256;
const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADER_COUNT: usize = 64;
const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_NARINFO_UPLOAD_BYTES: usize = 1024 * 1024;
const MAX_REALISATION_UPLOAD_BYTES: usize = 1024 * 1024;
const MAX_NAR_UPLOAD_BYTES: usize = 256 * 1024 * 1024;
const MAX_DECOMPRESSED_NAR_UPLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const CACHE_MUTATION_LOCK_TIMEOUT_MS: u64 = 30_000;
const MAX_LOG_READ_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CACHED_NARS: usize = 256;
const MAX_CACHED_NAR_BYTES: usize = 256 * 1024 * 1024;
const MAX_FILE_HASH_INDEX_ENTRIES: usize = 65_536;
const MAX_STAGED_NARS: usize = 64;
const MAX_STAGED_NAR_BYTES: usize = 512 * 1024 * 1024;
const MAX_PATHINFO_SCAN_ENTRIES: usize = 1_000_000;
const IDLE_READ_TIMEOUT_SECS: u64 = 30;
const BODY_READ_TIMEOUT_SECS: u64 = 300;
const MAX_REQUESTS_PER_CONNECTION: usize = 10_000;
const MAX_CHUNK_LINE_BYTES: usize = 256;
const MAX_TRAILER_LINES: usize = 32;
const NIX_HASH_B32_LEN: usize = 32;
const MAX_ROUTE_ID_LEN: usize = 256;

/// Compression algorithm used when serving NAR payloads from the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeCompression {
    /// Compress served NARs deterministically with zstd at `level`.
    Zstd { level: i32 },
    /// Serve uncompressed NARs (`Compression: none`).
    None,
}

impl Default for ServeCompression {
    fn default() -> Self {
        Self::Zstd {
            level: DEFAULT_ZSTD_LEVEL,
        }
    }
}

/// Configuration for the native Nix HTTP binary cache server.
#[derive(Clone)]
pub struct NixCacheServerConfig {
    /// Socket address to bind (`127.0.0.1:0` for an ephemeral port).
    pub bind: SocketAddr,
    /// Logical store prefix advertised in `/nix-cache-info` and `.narinfo`.
    pub store_dir: String,
    /// Binary cache priority advertised in `/nix-cache-info`.
    pub priority: u32,
    /// Compression mode for served NAR responses.
    pub compression: ServeCompression,
    /// Optional Ed25519 signing key; when set, served `.narinfo` responses are
    /// dynamically signed if not already signed by this key name.
    pub signing_key: Option<SigningKey<ed25519_dalek::SigningKey>>,
    /// Whether authenticated `PUT` upload endpoints are enabled.
    pub allow_upload: bool,
    /// Required bearer token for `PUT` upload endpoints when `allow_upload` is true.
    pub upload_bearer_token: Option<String>,
    /// Optional directory containing build logs served at `GET /log/<hash>`.
    pub log_dir: Option<PathBuf>,
    /// Optional directory for CA realisations served/stored at `/realisations/<id>.doi`.
    /// Defaults to `<store.state_dir()>/realisations` when `None`.
    pub realisations_dir: Option<PathBuf>,
}

impl Default for NixCacheServerConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: "/nix/store".to_string(),
            priority: DEFAULT_NIX_CACHE_PRIORITY,
            compression: ServeCompression::default(),
            signing_key: None,
            allow_upload: false,
            upload_bearer_token: None,
            log_dir: None,
            realisations_dir: None,
        }
    }
}

impl NixCacheServerConfig {
    /// Construct a default configuration targeting `bind` and using `store`'s prefix.
    pub fn for_store(bind: SocketAddr, store: &StoreHandle) -> Self {
        Self {
            bind,
            store_dir: store.store_dir().to_string(),
            ..Self::default()
        }
    }
}

impl fmt::Debug for NixCacheServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NixCacheServerConfig")
            .field("bind", &self.bind)
            .field("store_dir", &self.store_dir)
            .field("priority", &self.priority)
            .field("compression", &self.compression)
            .field("signing_key", &self.signing_key.as_ref().map(SigningKey::name))
            .field("allow_upload", &self.allow_upload)
            .field("upload_bearer_token", &self.upload_bearer_token.as_ref().map(|_| "<redacted>"))
            .field("log_dir", &self.log_dir)
            .field("realisations_dir", &self.realisations_dir)
            .finish()
    }
}

/// Handle to a running background Nix HTTP binary cache server.
pub struct NixCacheServerHandle {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Result<(), Error>>>,
}

impl NixCacheServerHandle {
    /// Bound socket address of the listening server.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Base HTTP URL of the server (`http://<addr>`).
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Trigger graceful shutdown and wait for the server task to finish.
    pub async fn shutdown(mut self) -> Result<(), Error> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.await.map_err(|err| Error::Store(format!("nix cache server task panicked: {err}")))??;
        }
        Ok(())
    }
}

impl Drop for NixCacheServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Bind and serve a Harmonia-compatible Nix HTTP binary cache until `shutdown` resolves.
pub async fn serve_nix_cache(
    store: Arc<StoreHandle>,
    config: NixCacheServerConfig,
    shutdown: impl Future<Output = ()>,
) -> Result<(), Error> {
    validate_server_config(&config)?;
    let listener = TcpListener::bind(config.bind)
        .await
        .map_err(|err| Error::Store(format!("binding nix cache server on {}: {err}", config.bind)))?;
    serve_listener(listener, store, config, shutdown).await
}

/// Bind and spawn a Nix HTTP binary cache server in the background, returning its
/// bound address and graceful shutdown handle.
pub async fn spawn_nix_cache_server(
    store: Arc<StoreHandle>,
    config: NixCacheServerConfig,
) -> Result<NixCacheServerHandle, Error> {
    validate_server_config(&config)?;
    let listener = TcpListener::bind(config.bind)
        .await
        .map_err(|err| Error::Store(format!("binding nix cache server on {}: {err}", config.bind)))?;
    let addr = listener
        .local_addr()
        .map_err(|err| Error::Store(format!("reading bound nix cache server address: {err}")))?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        serve_listener(listener, store, config, async {
            let _ = shutdown_rx.await;
        })
        .await
    });
    Ok(NixCacheServerHandle {
        addr,
        shutdown_tx: Some(shutdown_tx),
        task: Some(task),
    })
}

fn validate_server_config(config: &NixCacheServerConfig) -> Result<(), Error> {
    if config.store_dir.is_empty() || !config.store_dir.starts_with('/') {
        return Err(Error::Store(format!(
            "nix cache server store_dir must be an absolute path, got {:?}",
            config.store_dir
        )));
    }
    Ok(())
}

async fn serve_listener(
    listener: TcpListener,
    store: Arc<StoreHandle>,
    config: NixCacheServerConfig,
    shutdown: impl Future<Output = ()>,
) -> Result<(), Error> {
    let realisations_dir = config.realisations_dir.clone().unwrap_or_else(|| store.state_dir().join("realisations"));
    let state = Arc::new(ServerState {
        store,
        config,
        realisations_dir,
        nar_cache: Mutex::new(ServedNarCache::default()),
        staged_nars: Mutex::new(StagedNarCache::default()),
        mutation_mutex: Mutex::new(()),
    });
    let connection_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let (close_tx, close_rx) = watch::channel(false);

    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                let _ = close_tx.send(true);
                break;
            }
            accepted = listener.accept() => {
                let (stream, _peer) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!("nix cache server accept error: {err}");
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&connection_permits).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let conn_state = Arc::clone(&state);
                let mut conn_close = close_rx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_connection(stream, conn_state, &mut conn_close).await;
                });
            }
        }
    }

    Ok(())
}

// ── Shared server state & bounded caches ────────────────────────────────────

struct ServerState {
    store: Arc<StoreHandle>,
    config: NixCacheServerConfig,
    realisations_dir: PathBuf,
    nar_cache: Mutex<ServedNarCache>,
    staged_nars: Mutex<StagedNarCache>,
    mutation_mutex: Mutex<()>,
}

#[derive(Clone)]
struct CachedNarEntry {
    store_path_digest: [u8; 20],
    nar_sha256: [u8; 32],
    file_hash: [u8; 32],
    file_size: u64,
    compression: ServeCompression,
    payload_bytes: Arc<[u8]>,
}

#[derive(Default)]
struct ServedNarCache {
    /// Keyed by uncompressed `nar_sha256`.
    entries: HashMap<[u8; 32], CachedNarEntry>,
    /// Eviction order for `entries`.
    order: VecDeque<[u8; 32]>,
    /// Total cached payload bytes across `entries`.
    total_bytes: usize,
    /// Lightweight index: `file_hash` -> `store_path_digest` (survives payload eviction).
    file_hash_to_store_digest: HashMap<[u8; 32], [u8; 20]>,
    file_hash_order: VecDeque<[u8; 32]>,
}

impl ServedNarCache {
    fn get_by_nar_hash(&self, nar_sha256: &[u8; 32], compression: ServeCompression) -> Option<CachedNarEntry> {
        let entry = self.entries.get(nar_sha256)?;
        if entry.compression == compression {
            Some(entry.clone())
        } else {
            None
        }
    }

    fn get_by_file_hash(&self, file_hash: &[u8; 32], compression: ServeCompression) -> Option<CachedNarEntry> {
        self.entries
            .values()
            .find(|entry| entry.file_hash == *file_hash && entry.compression == compression)
            .cloned()
    }

    fn store_digest_for_file_hash(&self, file_hash: &[u8; 32]) -> Option<[u8; 20]> {
        self.file_hash_to_store_digest.get(file_hash).copied()
    }

    fn insert(&mut self, entry: CachedNarEntry) {
        self.record_file_hash_index(entry.file_hash, entry.store_path_digest);

        let payload_len = entry.payload_bytes.len();
        if payload_len > MAX_CACHED_NAR_BYTES {
            return;
        }

        if let Some(prev) = self.entries.remove(&entry.nar_sha256) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.payload_bytes.len());
            self.order.retain(|hash| hash != &entry.nar_sha256);
        }

        while self.entries.len() >= MAX_CACHED_NARS
            || self.total_bytes.saturating_add(payload_len) > MAX_CACHED_NAR_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.payload_bytes.len());
            }
        }

        self.total_bytes = self.total_bytes.saturating_add(payload_len);
        self.order.push_back(entry.nar_sha256);
        self.entries.insert(entry.nar_sha256, entry);
    }

    fn record_file_hash_index(&mut self, file_hash: [u8; 32], store_path_digest: [u8; 20]) {
        if let std::collections::hash_map::Entry::Occupied(mut occupied) =
            self.file_hash_to_store_digest.entry(file_hash)
        {
            occupied.insert(store_path_digest);
            return;
        }
        while self.file_hash_to_store_digest.len() >= MAX_FILE_HASH_INDEX_ENTRIES {
            let Some(oldest) = self.file_hash_order.pop_front() else {
                break;
            };
            self.file_hash_to_store_digest.remove(&oldest);
        }
        self.file_hash_order.push_back(file_hash);
        self.file_hash_to_store_digest.insert(file_hash, store_path_digest);
    }
}

struct StagedNar {
    bytes: Vec<u8>,
    sha256: [u8; 32],
}

#[derive(Default)]
struct StagedNarCache {
    entries: HashMap<String, StagedNar>,
    order: VecDeque<String>,
    total_bytes: usize,
}

impl StagedNarCache {
    fn insert(&mut self, name: String, bytes: Vec<u8>, sha256: [u8; 32]) -> Result<(), &'static str> {
        let len = bytes.len();
        if len > MAX_STAGED_NAR_BYTES {
            return Err("uploaded NAR exceeds staging buffer limit");
        }
        if let Some(prev) = self.entries.remove(&name) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes.len());
            self.order.retain(|existing| existing != &name);
        }
        while self.entries.len() >= MAX_STAGED_NARS || self.total_bytes.saturating_add(len) > MAX_STAGED_NAR_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes.len());
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(len);
        self.order.push_back(name.clone());
        self.entries.insert(name, StagedNar { bytes, sha256 });
        Ok(())
    }

    fn take(&mut self, name: &str) -> Option<StagedNar> {
        let removed = self.entries.remove(name)?;
        self.total_bytes = self.total_bytes.saturating_sub(removed.bytes.len());
        self.order.retain(|existing| existing != name);
        Some(removed)
    }
}

// ── HTTP/1.1 framing & connection handling ──────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpMethod {
    Get,
    Head,
    Put,
    Other,
}

#[derive(Debug)]
struct RequestHead {
    method: HttpMethod,
    target: String,
    version_is_1_1: bool,
    headers: Vec<(String, String)>,
    content_length: Option<u64>,
    is_chunked: bool,
    keep_alive: bool,
    expect_continue: bool,
}

impl RequestHead {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    cache_control: &'static str,
    extra_headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn ok(content_type: &'static str, cache_control: &'static str, body: Vec<u8>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type,
            cache_control,
            extra_headers: Vec::new(),
            body,
        }
    }

    fn text_error(status: u16, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            cache_control: "no-cache",
            extra_headers: Vec::new(),
            body: message.into().into_bytes(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::text_error(400, "Bad Request", message)
    }

    fn unauthorized(message: impl Into<String>) -> Self {
        let mut resp = Self::text_error(401, "Unauthorized", message);
        resp.extra_headers.push(("WWW-Authenticate", "Bearer".to_string()));
        resp
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::text_error(404, "Not Found", message)
    }

    fn method_not_allowed(allow: &'static str) -> Self {
        let mut resp = Self::text_error(405, "Method Not Allowed", "method not allowed\n");
        resp.extra_headers.push(("Allow", allow.to_string()));
        resp
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self::text_error(409, "Conflict", message)
    }

    fn payload_too_large(message: impl Into<String>) -> Self {
        Self::text_error(413, "Payload Too Large", message)
    }

    fn internal_error(message: impl Into<String>) -> Self {
        Self::text_error(500, "Internal Server Error", message)
    }
}

enum ReadHeadOutcome {
    Head(RequestHead),
    Eof,
    Error(HttpResponse),
}

async fn handle_connection(stream: TcpStream, state: Arc<ServerState>, close_rx: &mut watch::Receiver<bool>) {
    let _ = stream.set_nodelay(true);
    let mut reader = BufReader::new(stream);

    for _ in 0..MAX_REQUESTS_PER_CONNECTION {
        if *close_rx.borrow() {
            break;
        }
        let head = tokio::select! {
            _ = close_rx.changed() => break,
            outcome = read_request_head(&mut reader) => outcome,
        };
        let head = match head {
            ReadHeadOutcome::Head(head) => head,
            ReadHeadOutcome::Eof => break,
            ReadHeadOutcome::Error(resp) => {
                let _ = write_http_response(reader.get_mut(), &resp, false, false).await;
                break;
            }
        };

        let is_head = head.method == HttpMethod::Head;
        let has_request_body = head.content_length.unwrap_or(0) > 0 || head.is_chunked;

        // Validate path hygiene before reading any request body.
        let parsed_route = match parse_route(&head.target) {
            Ok(route) => route,
            Err(resp) => {
                let keep_alive = head.keep_alive && !has_request_body;
                if write_http_response(reader.get_mut(), &resp, is_head, keep_alive).await.is_err() || !keep_alive {
                    break;
                }
                continue;
            }
        };

        // Pre-validate method/upload auth before reading a potentially large PUT body.
        let (response, consumed_body) = match head.method {
            HttpMethod::Get | HttpMethod::Head => {
                if has_request_body {
                    (HttpResponse::bad_request("GET/HEAD requests must not include a body\n"), false)
                } else {
                    (dispatch_get(&state, parsed_route).await, true)
                }
            }
            HttpMethod::Put => handle_put_request(&state, &mut reader, &head, parsed_route).await,
            HttpMethod::Other => (HttpResponse::method_not_allowed("GET, HEAD, PUT"), !has_request_body),
        };

        let keep_alive = head.keep_alive && consumed_body && !*close_rx.borrow();
        if write_http_response(reader.get_mut(), &response, is_head, keep_alive).await.is_err() || !keep_alive {
            break;
        }
    }
}

async fn read_request_head(reader: &mut BufReader<TcpStream>) -> ReadHeadOutcome {
    let mut line_buf = Vec::with_capacity(256);
    let read_res = tokio::time::timeout(
        Duration::from_secs(IDLE_READ_TIMEOUT_SECS),
        read_line_bounded(reader, &mut line_buf, MAX_REQUEST_LINE_BYTES),
    )
    .await;

    let bytes_read = match read_res {
        Ok(Ok(0)) => return ReadHeadOutcome::Eof,
        Ok(Ok(n)) => n,
        Ok(Err(ReadLineError::TooLong)) => {
            return ReadHeadOutcome::Error(HttpResponse::text_error(414, "URI Too Long", "request line too long\n"));
        }
        Ok(Err(ReadLineError::Io)) | Err(_) => return ReadHeadOutcome::Eof,
    };

    if bytes_read == 0 {
        return ReadHeadOutcome::Eof;
    }

    let Ok(request_line) = std::str::from_utf8(trim_crlf(&line_buf)) else {
        return ReadHeadOutcome::Error(HttpResponse::bad_request("invalid UTF-8 in request line\n"));
    };

    let mut parts = request_line.split(' ');
    let (Some(method_str), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return ReadHeadOutcome::Error(HttpResponse::bad_request("malformed HTTP request line\n"));
    };

    let version_is_1_1 = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        _ => {
            return ReadHeadOutcome::Error(HttpResponse::text_error(
                505,
                "HTTP Version Not Supported",
                "unsupported HTTP version\n",
            ));
        }
    };

    let method = match method_str {
        "GET" => HttpMethod::Get,
        "HEAD" => HttpMethod::Head,
        "PUT" => HttpMethod::Put,
        _ => HttpMethod::Other,
    };
    let target = target.to_string();

    let mut headers = Vec::with_capacity(16);
    let mut total_header_bytes = 0usize;
    let mut content_length: Option<u64> = None;
    let mut is_chunked = false;
    let mut connection_header: Option<String> = None;
    let mut expect_continue = false;

    for _ in 0..=MAX_HEADER_COUNT {
        line_buf.clear();
        let res = tokio::time::timeout(
            Duration::from_secs(IDLE_READ_TIMEOUT_SECS),
            read_line_bounded(reader, &mut line_buf, MAX_HEADER_BYTES),
        )
        .await;

        let n = match res {
            Ok(Ok(0)) => return ReadHeadOutcome::Eof,
            Ok(Ok(n)) => n,
            Ok(Err(ReadLineError::TooLong)) => {
                return ReadHeadOutcome::Error(HttpResponse::text_error(
                    431,
                    "Request Header Fields Too Large",
                    "header line too large\n",
                ));
            }
            Ok(Err(ReadLineError::Io)) | Err(_) => return ReadHeadOutcome::Eof,
        };

        total_header_bytes = total_header_bytes.saturating_add(n);
        if total_header_bytes > MAX_HEADER_BYTES {
            return ReadHeadOutcome::Error(HttpResponse::text_error(
                431,
                "Request Header Fields Too Large",
                "headers exceed size limit\n",
            ));
        }

        let trimmed = trim_crlf(&line_buf);
        if trimmed.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADER_COUNT {
            return ReadHeadOutcome::Error(HttpResponse::text_error(
                431,
                "Request Header Fields Too Large",
                "too many headers\n",
            ));
        }

        let Ok(header_str) = std::str::from_utf8(trimmed) else {
            return ReadHeadOutcome::Error(HttpResponse::bad_request("invalid UTF-8 in header\n"));
        };
        let Some((name, value)) = header_str.split_once(':') else {
            return ReadHeadOutcome::Error(HttpResponse::bad_request("malformed HTTP header\n"));
        };
        let name = name.trim();
        if name.is_empty() {
            return ReadHeadOutcome::Error(HttpResponse::bad_request("empty HTTP header name\n"));
        }
        let value = value.trim();

        if name.eq_ignore_ascii_case("content-length") {
            let Ok(parsed) = value.parse::<u64>() else {
                return ReadHeadOutcome::Error(HttpResponse::bad_request("invalid Content-Length\n"));
            };
            if let Some(prev) = content_length
                && prev != parsed
            {
                return ReadHeadOutcome::Error(HttpResponse::bad_request("conflicting Content-Length headers\n"));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if value.eq_ignore_ascii_case("chunked") {
                is_chunked = true;
            } else {
                return ReadHeadOutcome::Error(HttpResponse::text_error(
                    501,
                    "Not Implemented",
                    "unsupported Transfer-Encoding\n",
                ));
            }
        } else if name.eq_ignore_ascii_case("connection") {
            connection_header = Some(value.to_ascii_lowercase());
        } else if name.eq_ignore_ascii_case("expect") && value.eq_ignore_ascii_case("100-continue") {
            expect_continue = true;
        }

        headers.push((name.to_ascii_lowercase(), value.to_string()));
    }

    if is_chunked && content_length.is_some() {
        return ReadHeadOutcome::Error(HttpResponse::bad_request(
            "both Transfer-Encoding and Content-Length specified\n",
        ));
    }

    let keep_alive = match connection_header.as_deref() {
        Some(conn) if conn.split(',').any(|tok| tok.trim() == "close") => false,
        Some(conn) if conn.split(',').any(|tok| tok.trim() == "keep-alive") => true,
        _ => version_is_1_1,
    };

    ReadHeadOutcome::Head(RequestHead {
        method,
        target,
        version_is_1_1,
        headers,
        content_length,
        is_chunked,
        keep_alive,
        expect_continue,
    })
}

enum ReadLineError {
    TooLong,
    Io,
}

async fn read_line_bounded<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, ReadLineError> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await.map_err(|_| ReadLineError::Io)?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total.saturating_add(take) > max_bytes {
                return Err(ReadLineError::TooLong);
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let avail_len = available.len();
        if total.saturating_add(avail_len) > max_bytes {
            return Err(ReadLineError::TooLong);
        }
        buf.extend_from_slice(available);
        reader.consume(avail_len);
        total += avail_len;
    }
}

fn trim_crlf(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

async fn read_request_body(
    reader: &mut BufReader<TcpStream>,
    head: &RequestHead,
    max_bytes: usize,
) -> Result<Vec<u8>, HttpResponse> {
    if head.is_chunked {
        return tokio::time::timeout(Duration::from_secs(BODY_READ_TIMEOUT_SECS), read_chunked_body(reader, max_bytes))
            .await
            .map_err(|_| HttpResponse::text_error(408, "Request Timeout", "timed out reading chunked body\n"))?;
    }

    let Some(content_length) = head.content_length else {
        return Ok(Vec::new());
    };
    let len = usize::try_from(content_length)
        .ok()
        .filter(|&n| n <= max_bytes)
        .ok_or_else(|| HttpResponse::payload_too_large("request body exceeds maximum allowed size\n"))?;
    if len == 0 {
        return Ok(Vec::new());
    }

    let mut body = vec![0u8; len];
    tokio::time::timeout(Duration::from_secs(BODY_READ_TIMEOUT_SECS), reader.read_exact(&mut body))
        .await
        .map_err(|_| HttpResponse::text_error(408, "Request Timeout", "timed out reading request body\n"))?
        .map_err(|_| HttpResponse::bad_request("unexpected EOF while reading request body\n"))?;
    Ok(body)
}

async fn read_chunked_body(reader: &mut BufReader<TcpStream>, max_bytes: usize) -> Result<Vec<u8>, HttpResponse> {
    let mut body = Vec::new();
    let mut line = Vec::with_capacity(64);
    loop {
        line.clear();
        let n = read_line_bounded(reader, &mut line, MAX_CHUNK_LINE_BYTES)
            .await
            .map_err(|_| HttpResponse::bad_request("malformed chunk header\n"))?;
        if n == 0 {
            return Err(HttpResponse::bad_request("unexpected EOF in chunked body\n"));
        }
        let header_str =
            std::str::from_utf8(trim_crlf(&line)).map_err(|_| HttpResponse::bad_request("non-UTF8 chunk size\n"))?;
        let size_hex = header_str.split(';').next().unwrap_or("").trim();
        let chunk_size =
            usize::from_str_radix(size_hex, 16).map_err(|_| HttpResponse::bad_request("invalid chunk size\n"))?;

        if chunk_size == 0 {
            for _ in 0..=MAX_TRAILER_LINES {
                line.clear();
                let trailer_n = read_line_bounded(reader, &mut line, MAX_HEADER_BYTES)
                    .await
                    .map_err(|_| HttpResponse::bad_request("malformed chunk trailer\n"))?;
                if trailer_n == 0 || trim_crlf(&line).is_empty() {
                    break;
                }
            }
            return Ok(body);
        }

        if body.len().saturating_add(chunk_size) > max_bytes {
            return Err(HttpResponse::payload_too_large("chunked request body exceeds maximum allowed size\n"));
        }

        let start = body.len();
        body.resize(start + chunk_size, 0);
        reader
            .read_exact(&mut body[start..])
            .await
            .map_err(|_| HttpResponse::bad_request("unexpected EOF in chunk data\n"))?;

        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .await
            .map_err(|_| HttpResponse::bad_request("unexpected EOF after chunk data\n"))?;
        if crlf != *b"\r\n" {
            return Err(HttpResponse::bad_request("missing CRLF after chunk data\n"));
        }
    }
}

async fn write_http_response(
    stream: &mut TcpStream,
    response: &HttpResponse,
    is_head: bool,
    keep_alive: bool,
) -> std::io::Result<()> {
    let mut header_buf = String::with_capacity(256);
    use std::fmt::Write as _;
    let _ = write!(
        header_buf,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: {}\r\n",
        response.status,
        response.reason,
        response.content_type,
        response.body.len(),
        response.cache_control,
    );
    for (name, value) in &response.extra_headers {
        let _ = write!(header_buf, "{name}: {value}\r\n");
    }
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let _ = write!(header_buf, "Connection: {conn}\r\n\r\n");

    stream.write_all(header_buf.as_bytes()).await?;
    if !is_head && !response.body.is_empty() {
        stream.write_all(&response.body).await?;
    }
    stream.flush().await
}

// ── Routing & path-traversal rejection ──────────────────────────────────────

#[derive(Debug)]
enum Route {
    NixCacheInfo,
    Healthz,
    NarInfo(String),
    NarListing(String),
    Nar(String),
    Realisation(String),
    BuildLog(String),
    NotFound,
}

fn parse_route(raw_target: &str) -> Result<Route, HttpResponse> {
    if !raw_target.starts_with('/') {
        return Err(HttpResponse::bad_request("request target must start with '/'\n"));
    }
    let path_only = raw_target.split_once('?').map_or(raw_target, |(path, _)| path);
    if path_only.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\') {
        return Err(HttpResponse::bad_request("invalid control or backslash character in path\n"));
    }
    // Reject obvious traversal or encoded path separators before decoding.
    if contains_raw_traversal_or_encoded_sep(path_only) {
        return Err(HttpResponse::bad_request("path traversal is forbidden\n"));
    }

    let trimmed = path_only.strip_prefix('/').unwrap_or(path_only);
    if trimmed.is_empty() {
        return Ok(Route::NotFound);
    }

    let mut segments = Vec::with_capacity(4);
    for raw_seg in trimmed.split('/') {
        if raw_seg.is_empty() {
            return Err(HttpResponse::bad_request("empty path segment is forbidden\n"));
        }
        let decoded = percent_decode_segment(raw_seg)
            .ok_or_else(|| HttpResponse::bad_request("invalid percent-encoding in path\n"))?;
        if decoded == "."
            || decoded == ".."
            || decoded.contains("..")
            || decoded.contains('/')
            || decoded.contains('\\')
            || decoded.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(HttpResponse::bad_request("path traversal is forbidden\n"));
        }
        segments.push(decoded);
    }

    match segments.as_slice() {
        [single] if single == "nix-cache-info" => Ok(Route::NixCacheInfo),
        [single] if single == "healthz" => Ok(Route::Healthz),
        [single] if single.ends_with(".narinfo") => {
            let hash = single.strip_suffix(".narinfo").unwrap_or("");
            Ok(Route::NarInfo(hash.to_string()))
        }
        [single] if single.ends_with(".ls") => {
            let hash = single.strip_suffix(".ls").unwrap_or("");
            Ok(Route::NarListing(hash.to_string()))
        }
        [prefix, name] if prefix == "nar" => Ok(Route::Nar(name.clone())),
        [prefix, name] if prefix == "realisations" && name.ends_with(".doi") => {
            let id = name.strip_suffix(".doi").unwrap_or("");
            Ok(Route::Realisation(id.to_string()))
        }
        [prefix, hash] if prefix == "log" => Ok(Route::BuildLog(hash.clone())),
        _ => Ok(Route::NotFound),
    }
}

fn contains_raw_traversal_or_encoded_sep(path: &str) -> bool {
    if path.contains("..") {
        return true;
    }
    let bytes = path.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i] == b'%' {
            let hi = bytes[i + 1].to_ascii_lowercase();
            let lo = bytes[i + 2].to_ascii_lowercase();
            if matches!((hi, lo), (b'2', b'f') | (b'5', b'c') | (b'0', b'0')) {
                return true;
            }
        }
    }
    false
}

fn percent_decode_segment(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = from_hex_digit(bytes[i + 1])?;
            let lo = from_hex_digit(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_store_path_digest(hash_str: &str) -> Option<[u8; 20]> {
    if hash_str.len() != NIX_HASH_B32_LEN {
        return None;
    }
    nixbase32::decode_fixed::<20>(hash_str).ok()
}

fn decode_nar_hash_32(hash_str: &str) -> Option<[u8; 32]> {
    if let Ok(decoded) = nixbase32::decode_fixed::<32>(hash_str) {
        return Some(decoded);
    }
    if hash_str.len() == 64
        && let Ok(decoded) = data_encoding::HEXLOWER_PERMISSIVE.decode(hash_str.as_bytes())
        && decoded.len() == 32
    {
        let mut out = [0u8; 32];
        out.copy_from_slice(&decoded);
        return Some(out);
    }
    None
}

fn is_valid_realisation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ROUTE_ID_LEN
        && !id.starts_with('.')
        && !id.contains("..")
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'!' | b'.' | b'-'))
}

fn is_valid_nar_upload_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_ROUTE_ID_LEN || name.starts_with('.') || name.contains("..") {
        return false;
    }
    let has_known_suffix = name.ends_with(".nar")
        || name.ends_with(".nar.zst")
        || name.ends_with(".nar.zstd")
        || name.ends_with(".nar.xz")
        || name.ends_with(".nar.gz")
        || name.ends_with(".nar.bz2");
    has_known_suffix && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

// ── GET / HEAD route handlers ───────────────────────────────────────────────

async fn dispatch_get(state: &ServerState, route: Route) -> HttpResponse {
    match route {
        Route::NixCacheInfo => handle_get_nix_cache_info(state),
        Route::Healthz => handle_get_healthz(state).await,
        Route::NarInfo(hash) => handle_get_narinfo(state, &hash).await,
        Route::NarListing(hash) => handle_get_nar_listing(state, &hash).await,
        Route::Nar(name) => handle_get_nar(state, &name).await,
        Route::Realisation(id) => handle_get_realisation(state, &id).await,
        Route::BuildLog(hash) => handle_get_log(state, &hash).await,
        Route::NotFound => HttpResponse::not_found("not found\n"),
    }
}

fn handle_get_nix_cache_info(state: &ServerState) -> HttpResponse {
    let body = format!("StoreDir: {}\nWantMassQuery: 1\nPriority: {}\n", state.config.store_dir, state.config.priority);
    HttpResponse::ok("text/x-nix-cache-info", "public, max-age=3600", body.into_bytes())
}

#[derive(Serialize)]
struct HealthzResponse<'a> {
    status: &'static str,
    store_dir: &'a str,
    path_count: u64,
}

async fn handle_get_healthz(state: &ServerState) -> HttpResponse {
    let mut stream = state.store.pathinfo_service().list();
    let mut path_count: u64 = 0;
    for _ in 0..MAX_PATHINFO_SCAN_ENTRIES {
        let Some(item) = stream.next().await else {
            break;
        };
        if let Err(err) = item {
            return HttpResponse::internal_error(format!("failed to list pathinfos: {err}\n"));
        }
        path_count = path_count.saturating_add(1);
    }

    let payload = HealthzResponse {
        status: "ok",
        store_dir: &state.config.store_dir,
        path_count,
    };
    match serde_json::to_vec(&payload) {
        Ok(json) => HttpResponse::ok("application/json", "no-cache", json),
        Err(err) => HttpResponse::internal_error(format!("failed to serialize healthz: {err}\n")),
    }
}

async fn handle_get_narinfo(state: &ServerState, hash_str: &str) -> HttpResponse {
    let Some(digest) = decode_store_path_digest(hash_str) else {
        return HttpResponse::not_found("unknown store path hash\n");
    };

    let path_info = match state.store.pathinfo_service().get(digest).await {
        Ok(Some(pi)) => pi,
        Ok(None) => return HttpResponse::not_found("narinfo not found\n"),
        Err(err) => return HttpResponse::internal_error(format!("pathinfo lookup failed: {err}\n")),
    };

    let served_nar = match get_or_prepare_served_nar(state, &path_info, state.config.compression).await {
        Ok(entry) => entry,
        Err(err) => return HttpResponse::internal_error(format!("failed to prepare NAR: {err}\n")),
    };

    let nar_url = match state.config.compression {
        ServeCompression::Zstd { .. } => format!("nar/{}.nar.zst", nixbase32::encode(&served_nar.file_hash)),
        ServeCompression::None => format!("nar/{}.nar", nixbase32::encode(&served_nar.file_hash)),
    };

    let text = match render_narinfo_text(state, &path_info, &nar_url, &served_nar) {
        Ok(text) => text,
        Err(err) => return HttpResponse::internal_error(format!("failed to render narinfo: {err}\n")),
    };

    HttpResponse::ok("text/x-nix-narinfo", "public, max-age=3600", text.into_bytes())
}

fn render_narinfo_text(
    state: &ServerState,
    path_info: &PathInfo,
    nar_url: &str,
    served_nar: &CachedNarEntry,
) -> Result<String, Error> {
    let normalized_deriver = path_info.deriver.as_ref().map(normalize_narinfo_deriver).transpose()?;
    let mut narinfo = path_info.to_narinfo();
    narinfo.deriver = normalized_deriver.as_ref().map(StorePath::as_ref);
    narinfo.url = nar_url;
    narinfo.compression = match state.config.compression {
        ServeCompression::Zstd { .. } => Some("zstd"),
        ServeCompression::None => None,
    };
    narinfo.file_hash = Some(served_nar.file_hash);
    narinfo.file_size = Some(served_nar.file_size);

    if let Some(signing_key) = &state.config.signing_key {
        let already_signed = narinfo.signatures.iter().any(|sig| *sig.name() == signing_key.name());
        if !already_signed {
            narinfo.add_signature_with_store_dir(signing_key, &state.config.store_dir);
        }
    }

    Ok(narinfo.to_string_with_store_dir(&state.config.store_dir))
}

fn normalize_narinfo_deriver(deriver: &StorePath<String>) -> Result<StorePath<String>, Error> {
    let normalized_name = deriver.name().strip_suffix(".drv").unwrap_or_else(|| deriver.name());
    if normalized_name.is_empty() {
        return Err(Error::Export("deriver name is empty after stripping .drv".to_string()));
    }
    StorePath::from_name_and_digest_fixed(normalized_name, *deriver.digest())
        .map_err(|err| Error::Export(format!("normalizing narinfo deriver {deriver}: {err}")))
}

async fn get_or_prepare_served_nar(
    state: &ServerState,
    path_info: &PathInfo,
    compression: ServeCompression,
) -> Result<CachedNarEntry, Error> {
    {
        let cache = state.nar_cache.lock().await;
        if let Some(existing) = cache.get_by_nar_hash(&path_info.nar_sha256, compression) {
            return Ok(existing);
        }
    }

    let mut nar_bytes = Vec::with_capacity(usize::try_from(path_info.nar_size).unwrap_or(0).min(1024 * 1024));
    state.store.render_nar(&path_info.node, &mut nar_bytes).await?;

    let actual_nar_sha256: [u8; 32] = Sha256::digest(&nar_bytes).into();
    let actual_nar_size =
        u64::try_from(nar_bytes.len()).map_err(|_| Error::Export("rendered NAR size exceeds u64".to_string()))?;
    if actual_nar_sha256 != path_info.nar_sha256 || actual_nar_size != path_info.nar_size {
        return Err(Error::Export(format!(
            "rendered NAR mismatch for {}: expected size {} hash {}, observed size {} hash {}",
            path_info.store_path,
            path_info.nar_size,
            nixbase32::encode(&path_info.nar_sha256),
            actual_nar_size,
            nixbase32::encode(&actual_nar_sha256),
        )));
    }

    let (payload, file_hash) = match compression {
        ServeCompression::None => (nar_bytes, actual_nar_sha256),
        ServeCompression::Zstd { level } => {
            let compressed =
                tokio::task::spawn_blocking(move || zstd::stream::encode_all(Cursor::new(nar_bytes), level))
                    .await
                    .map_err(|err| Error::Export(format!("zstd compression task panicked: {err}")))?
                    .map_err(|err| Error::Export(format!("zstd compression failed: {err}")))?;
            let compressed_hash: [u8; 32] = Sha256::digest(&compressed).into();
            (compressed, compressed_hash)
        }
    };

    let file_size =
        u64::try_from(payload.len()).map_err(|_| Error::Export("served NAR payload size exceeds u64".to_string()))?;

    let entry = CachedNarEntry {
        store_path_digest: *path_info.store_path.digest(),
        nar_sha256: actual_nar_sha256,
        file_hash,
        file_size,
        compression,
        payload_bytes: Arc::from(payload),
    };

    {
        let mut cache = state.nar_cache.lock().await;
        cache.insert(entry.clone());
    }
    Ok(entry)
}

async fn handle_get_nar(state: &ServerState, name: &str) -> HttpResponse {
    let (hash_str, requested_compression, content_type) = if let Some(h) = name.strip_suffix(".nar.zst") {
        let level = match state.config.compression {
            ServeCompression::Zstd { level } => level,
            ServeCompression::None => DEFAULT_ZSTD_LEVEL,
        };
        (h, ServeCompression::Zstd { level }, "application/zstd")
    } else if let Some(h) = name.strip_suffix(".nar") {
        (h, ServeCompression::None, "application/x-nix-nar")
    } else {
        return HttpResponse::not_found("unsupported NAR suffix\n");
    };

    let Some(requested_hash) = decode_nar_hash_32(hash_str) else {
        return HttpResponse::not_found("invalid NAR hash\n");
    };

    // Fast path: check in-memory cache by file_hash or nar_sha256.
    let cached_store_digest = {
        let cache = state.nar_cache.lock().await;
        if let Some(hit) = cache.get_by_file_hash(&requested_hash, requested_compression) {
            return HttpResponse::ok(
                content_type,
                "public, max-age=31536000, immutable",
                hit.payload_bytes.as_ref().to_vec(),
            );
        }
        if let Some(hit) = cache.get_by_nar_hash(&requested_hash, requested_compression) {
            return HttpResponse::ok(
                content_type,
                "public, max-age=31536000, immutable",
                hit.payload_bytes.as_ref().to_vec(),
            );
        }
        cache.store_digest_for_file_hash(&requested_hash)
    };

    // Index hit after byte-cache eviction: look up exact PathInfo directly.
    if let Some(store_digest) = cached_store_digest
        && let Ok(Some(pi)) = state.store.pathinfo_service().get(store_digest).await
    {
        match get_or_prepare_served_nar(state, &pi, requested_compression).await {
            Ok(entry) if entry.file_hash == requested_hash || entry.nar_sha256 == requested_hash => {
                return HttpResponse::ok(
                    content_type,
                    "public, max-age=31536000, immutable",
                    entry.payload_bytes.as_ref().to_vec(),
                );
            }
            Ok(_) => {}
            Err(err) => return HttpResponse::internal_error(format!("failed to prepare NAR: {err}\n")),
        }
    }

    // Cold-cache fallback: scan PathInfos to match nar_sha256 (or compressed file_hash).
    let mut stream = state.store.pathinfo_service().list();
    let mut candidates = Vec::new();
    for _ in 0..MAX_PATHINFO_SCAN_ENTRIES {
        let Some(item) = stream.next().await else {
            break;
        };
        let pi = match item {
            Ok(pi) => pi,
            Err(err) => return HttpResponse::internal_error(format!("pathinfo scan failed: {err}\n")),
        };
        if pi.nar_sha256 == requested_hash {
            return match get_or_prepare_served_nar(state, &pi, requested_compression).await {
                Ok(entry) => HttpResponse::ok(
                    content_type,
                    "public, max-age=31536000, immutable",
                    entry.payload_bytes.as_ref().to_vec(),
                ),
                Err(err) => HttpResponse::internal_error(format!("failed to prepare NAR: {err}\n")),
            };
        }
        if matches!(requested_compression, ServeCompression::Zstd { .. }) {
            candidates.push(pi);
        }
    }

    // If a client requested `/nar/<file_hash>.nar.zst` on a cold cache before `.narinfo`,
    // check compressed hashes of candidates.
    for pi in candidates {
        match get_or_prepare_served_nar(state, &pi, requested_compression).await {
            Ok(entry) if entry.file_hash == requested_hash => {
                return HttpResponse::ok(
                    content_type,
                    "public, max-age=31536000, immutable",
                    entry.payload_bytes.as_ref().to_vec(),
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(store_path = %pi.store_path, "skipping unreadable NAR during cold file_hash scan: {err}");
            }
        }
    }

    HttpResponse::not_found("NAR not found\n")
}

// ── NAR listing (.ls) ───────────────────────────────────────────────────────

async fn handle_get_nar_listing(state: &ServerState, hash_str: &str) -> HttpResponse {
    let Some(digest) = decode_store_path_digest(hash_str) else {
        return HttpResponse::not_found("unknown store path hash\n");
    };

    let path_info = match state.store.pathinfo_service().get(digest).await {
        Ok(Some(pi)) => pi,
        Ok(None) => return HttpResponse::not_found("store path not found\n"),
        Err(err) => return HttpResponse::internal_error(format!("pathinfo lookup failed: {err}\n")),
    };

    let listing = match crate::nar_listing::build_nar_listing(&state.store, &path_info.node).await {
        Ok(listing) => listing,
        Err(err) => return HttpResponse::internal_error(format!("failed to build NAR listing: {err}\n")),
    };

    match listing.to_json_bytes() {
        Ok(json) => HttpResponse::ok("application/json", "public, max-age=31536000, immutable", json),
        Err(err) => HttpResponse::internal_error(format!("failed to serialize NAR listing: {err}\n")),
    }
}

// ── Realisations & build logs ───────────────────────────────────────────────

async fn handle_get_realisation(state: &ServerState, id: &str) -> HttpResponse {
    if !is_valid_realisation_id(id) {
        return HttpResponse::bad_request("invalid realisation id\n");
    }
    let path = state.realisations_dir.join(format!("{id}.doi"));
    match tokio::fs::read(&path).await {
        Ok(bytes) => HttpResponse::ok("application/json", "public, max-age=3600", bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => HttpResponse::not_found("realisation not found\n"),
        Err(err) => HttpResponse::internal_error(format!("reading realisation: {err}\n")),
    }
}

async fn handle_get_log(state: &ServerState, hash_str: &str) -> HttpResponse {
    let Some(log_dir) = state.config.log_dir.as_ref() else {
        return HttpResponse::not_found("build logs not configured\n");
    };
    if decode_store_path_digest(hash_str).is_none() {
        return HttpResponse::not_found("unknown build log hash\n");
    }

    let candidates = [
        log_dir.join(hash_str),
        log_dir.join(format!("{hash_str}.log")),
        log_dir.join(&hash_str[..2]).join(&hash_str[2..]),
        log_dir.join(&hash_str[..2]).join(format!("{}.log", &hash_str[2..])),
    ];

    for candidate in &candidates {
        match read_bounded_file(candidate, MAX_LOG_READ_BYTES).await {
            Ok(Some(bytes)) => {
                return HttpResponse::ok("text/plain; charset=utf-8", "public, max-age=3600", bytes);
            }
            Ok(None) => continue,
            Err(resp) => return resp,
        }
    }

    HttpResponse::not_found("build log not found\n")
}

async fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, HttpResponse> {
    let metadata = match tokio::fs::metadata(path).await {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(HttpResponse::internal_error(format!("stat log file: {err}\n"))),
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    if metadata.len() > max_bytes {
        return Err(HttpResponse::internal_error("log file exceeds maximum serve size\n"));
    }
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(HttpResponse::internal_error(format!("reading log file: {err}\n"))),
    }
}

// ── Authenticated PUT ingress ───────────────────────────────────────────────

async fn handle_put_request(
    state: &ServerState,
    reader: &mut BufReader<TcpStream>,
    head: &RequestHead,
    route: Route,
) -> (HttpResponse, bool) {
    let has_body = head.content_length.unwrap_or(0) > 0 || head.is_chunked;

    // Upload capability check first: 405 when allow_upload is false.
    if !state.config.allow_upload {
        return (HttpResponse::method_not_allowed("GET, HEAD"), !has_body);
    }

    // Only upload-capable routes accept PUT.
    let max_body_bytes = match &route {
        Route::Nar(_) => MAX_NAR_UPLOAD_BYTES,
        Route::NarInfo(_) | Route::NarListing(_) => MAX_NARINFO_UPLOAD_BYTES,
        Route::Realisation(_) => MAX_REALISATION_UPLOAD_BYTES,
        _ => return (HttpResponse::method_not_allowed("GET, HEAD"), !has_body),
    };

    // Constant-time Bearer token check: fail closed if token is unset or mismatched.
    if !authorize_upload(state, head) {
        return (HttpResponse::unauthorized("valid Bearer token required for upload\n"), !has_body);
    }

    // Enforce Content-Length limit before signaling 100 Continue.
    if let Some(cl) = head.content_length
        && !usize::try_from(cl).is_ok_and(|n| n <= max_body_bytes)
    {
        return (HttpResponse::payload_too_large("upload payload exceeds size limit\n"), false);
    }

    if head.expect_continue && head.version_is_1_1 {
        if reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await.is_err() {
            return (HttpResponse::internal_error("connection write failed\n"), false);
        }
        let _ = reader.get_mut().flush().await;
    }

    let body = match read_request_body(reader, head, max_body_bytes).await {
        Ok(body) => body,
        Err(resp) => return (resp, false),
    };

    let response = match route {
        Route::Nar(name) => handle_put_nar(state, &name, body).await,
        Route::NarInfo(hash) => handle_put_narinfo(state, &hash, body).await,
        Route::NarListing(hash) => handle_put_nar_listing(&hash, &body),
        Route::Realisation(id) => handle_put_realisation(state, &id, body).await,
        _ => HttpResponse::method_not_allowed("GET, HEAD"),
    };
    (response, true)
}

fn authorize_upload(state: &ServerState, head: &RequestHead) -> bool {
    let Some(expected_token) = state.config.upload_bearer_token.as_deref() else {
        return false;
    };
    if expected_token.is_empty() {
        return false;
    }
    let Some(auth_header) = head.header("authorization") else {
        return false;
    };
    let Some((scheme, provided_token)) = auth_header.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    constant_time_eq(provided_token.trim().as_bytes(), expected_token.as_bytes())
}

fn constant_time_eq(provided: &[u8], expected: &[u8]) -> bool {
    let mut diff = provided.len() ^ expected.len();
    for (idx, &exp_byte) in expected.iter().enumerate() {
        let prov_byte = provided.get(idx).copied().unwrap_or(0);
        diff |= usize::from(prov_byte ^ exp_byte);
    }
    std::hint::black_box(diff) == 0
}

async fn handle_put_nar(state: &ServerState, name: &str, body: Vec<u8>) -> HttpResponse {
    if !is_valid_nar_upload_name(name) {
        return HttpResponse::bad_request("invalid NAR filename\n");
    }
    let sha256: [u8; 32] = Sha256::digest(&body).into();
    let mut staged = state.staged_nars.lock().await;
    if let Err(msg) = staged.insert(name.to_string(), body, sha256) {
        return HttpResponse::payload_too_large(format!("{msg}\n"));
    }
    HttpResponse::ok("text/plain; charset=utf-8", "no-cache", b"ok\n".to_vec())
}

async fn handle_put_narinfo(state: &ServerState, hash_str: &str, body: Vec<u8>) -> HttpResponse {
    let Some(url_digest) = decode_store_path_digest(hash_str) else {
        return HttpResponse::bad_request("invalid store path hash in narinfo URL\n");
    };
    let Ok(text) = std::str::from_utf8(&body) else {
        return HttpResponse::bad_request("narinfo body must be valid UTF-8\n");
    };
    let narinfo = match NarInfo::parse_with_store_dir(text, &state.config.store_dir) {
        Ok(ni) => ni,
        Err(err) => return HttpResponse::bad_request(format!("invalid narinfo: {err}\n")),
    };
    if *narinfo.store_path.digest() != url_digest {
        return HttpResponse::bad_request("narinfo StorePath digest does not match URL hash\n");
    }

    let Some(nar_name) = narinfo.url.strip_prefix("nar/") else {
        return HttpResponse::bad_request("narinfo URL must be a relative nar/<name> path\n");
    };
    if !is_valid_nar_upload_name(nar_name) {
        return HttpResponse::bad_request("narinfo URL references invalid NAR filename\n");
    }

    let staged = {
        let mut staged_map = state.staged_nars.lock().await;
        staged_map.take(nar_name)
    };
    let Some(staged) = staged else {
        return HttpResponse::bad_request(format!("referenced NAR nar/{nar_name} must be uploaded first\n"));
    };

    if let Some(expected_file_size) = narinfo.file_size
        && u64::try_from(staged.bytes.len()).ok() != Some(expected_file_size)
    {
        return HttpResponse::bad_request("uploaded NAR size does not match narinfo FileSize\n");
    }
    if let Some(expected_file_hash) = narinfo.file_hash
        && staged.sha256 != expected_file_hash
    {
        return HttpResponse::bad_request("uploaded NAR hash does not match narinfo FileHash\n");
    }

    if narinfo.nar_size > MAX_DECOMPRESSED_NAR_UPLOAD_BYTES {
        return HttpResponse::payload_too_large(format!(
            "narinfo NarSize {} exceeds decompressed upload limit {MAX_DECOMPRESSED_NAR_UPLOAD_BYTES}\n",
            narinfo.nar_size
        ));
    }

    let Some(decoded_reader) = build_decompression_reader(staged.bytes, narinfo.compression) else {
        return HttpResponse::bad_request(format!("unsupported narinfo compression {:?}\n", narinfo.compression));
    };

    // Fast-fail conflict check before decompressing if an incompatible PathInfo already exists.
    match state.store.pathinfo_service().get(url_digest).await {
        Ok(Some(existing)) if existing.nar_sha256 != narinfo.nar_hash || existing.nar_size != narinfo.nar_size => {
            return HttpResponse::conflict("store path already exists with a different NAR digest\n");
        }
        Ok(_) => {}
        Err(err) => return HttpResponse::internal_error(format!("checking existing PathInfo failed: {err}\n")),
    }

    let mut bounded_reader = decoded_reader.take(narinfo.nar_size.saturating_add(1));
    let (node, actual_nar_sha256, actual_nar_size) = match ingest_nar_and_hash(
        state.store.blob_service(),
        state.store.directory_service(),
        &mut bounded_reader,
        &narinfo.ca,
    )
    .await
    {
        Ok(result) => result,
        Err(err) => return HttpResponse::bad_request(format!("NAR ingestion failed: {err}\n")),
    };

    if actual_nar_sha256 != narinfo.nar_hash || actual_nar_size != narinfo.nar_size {
        return HttpResponse::bad_request("ingested NAR hash or size does not match narinfo NarHash/NarSize\n");
    }

    let path_info = PathInfo {
        store_path: narinfo.store_path.to_owned(),
        node,
        references: narinfo.references.iter().map(StorePathRef::to_owned).collect(),
        nar_sha256: actual_nar_sha256,
        nar_size: actual_nar_size,
        signatures: narinfo.signatures.iter().map(|sig| sig.to_owned()).collect(),
        deriver: narinfo.deriver.map(|drv| drv.to_owned()),
        ca: narinfo.ca.clone(),
    };

    // Serialize check-and-commit under in-process mutex + cross-process StoreMutationGuard.
    let _inproc_guard = state.mutation_mutex.lock().await;
    let state_dir = state.store.state_dir().to_path_buf();
    let _file_guard = if !state_dir.as_os_str().is_empty() {
        match tokio::task::spawn_blocking(move || {
            StoreMutationGuard::acquire_wait_bounded(
                &state_dir,
                "nix-cache-put-narinfo",
                CACHE_MUTATION_LOCK_TIMEOUT_MS,
            )
        })
        .await
        {
            Ok(Ok(guard)) => Some(guard),
            Ok(Err(err)) => {
                return HttpResponse::internal_error(format!("acquiring store mutation lock failed: {err}\n"));
            }
            Err(err) => {
                return HttpResponse::internal_error(format!("store mutation lock task panicked: {err}\n"));
            }
        }
    } else {
        None
    };

    match state.store.pathinfo_service().get(url_digest).await {
        Ok(Some(existing)) if existing.nar_sha256 != actual_nar_sha256 || existing.nar_size != actual_nar_size => {
            return HttpResponse::conflict("store path already exists with a different NAR digest\n");
        }
        Ok(_) => {}
        Err(err) => return HttpResponse::internal_error(format!("checking existing PathInfo failed: {err}\n")),
    }

    if let Err(err) = state.store.pathinfo_service().put(path_info).await {
        return HttpResponse::internal_error(format!("persisting uploaded PathInfo failed: {err}\n"));
    }

    HttpResponse::ok("text/plain; charset=utf-8", "no-cache", b"ok\n".to_vec())
}

fn build_decompression_reader(bytes: Vec<u8>, compression: Option<&str>) -> Option<Box<dyn AsyncRead + Unpin + Send>> {
    let cursor = BufReader::new(Cursor::new(bytes));
    match compression {
        None | Some("none") => Some(Box::new(cursor)),
        Some("zstd") => {
            let mut decoder = ZstdDecoder::new(cursor);
            decoder.multiple_members(true);
            Some(Box::new(decoder))
        }
        Some("gzip") => {
            let mut decoder = GzipDecoder::new(cursor);
            decoder.multiple_members(true);
            Some(Box::new(decoder))
        }
        Some("bzip2") => {
            let mut decoder = BzDecoder::new(cursor);
            decoder.multiple_members(true);
            Some(Box::new(decoder))
        }
        Some("xz") => {
            let mut decoder = XzDecoder::new(cursor);
            decoder.multiple_members(true);
            Some(Box::new(decoder))
        }
        Some(_) => None,
    }
}

fn handle_put_nar_listing(hash_str: &str, body: &[u8]) -> HttpResponse {
    if decode_store_path_digest(hash_str).is_none() {
        return HttpResponse::bad_request("invalid store path hash in .ls URL\n");
    }
    if serde_json::from_slice::<serde_json::Value>(body).is_err() {
        return HttpResponse::bad_request("NAR listing body must be valid JSON\n");
    }
    // Listings are served dynamically from castore; acknowledge valid uploads cleanly.
    HttpResponse::ok("text/plain; charset=utf-8", "no-cache", b"ok\n".to_vec())
}

async fn handle_put_realisation(state: &ServerState, id: &str, body: Vec<u8>) -> HttpResponse {
    if !is_valid_realisation_id(id) {
        return HttpResponse::bad_request("invalid realisation id\n");
    }
    if serde_json::from_slice::<serde_json::Value>(&body).is_err() {
        return HttpResponse::bad_request("realisation body must be valid JSON\n");
    }
    if let Err(err) = tokio::fs::create_dir_all(&state.realisations_dir).await {
        return HttpResponse::internal_error(format!("creating realisations directory: {err}\n"));
    }
    let final_path = state.realisations_dir.join(format!("{id}.doi"));
    let tmp_path = state.realisations_dir.join(format!("{id}.doi.tmp"));
    if let Err(err) = tokio::fs::write(&tmp_path, &body).await {
        return HttpResponse::internal_error(format!("writing temporary realisation: {err}\n"));
    }
    if let Err(err) = tokio::fs::rename(&tmp_path, &final_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return HttpResponse::internal_error(format!("persisting realisation: {err}\n"));
    }
    HttpResponse::ok("text/plain; charset=utf-8", "no-cache", b"ok\n".to_vec())
}

// ── End-to-End Integration Tests ────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use nix_compat::narinfo::VerifyingKey;
    use snix_castore::B3Digest;
    use snix_castore::Directory;
    use snix_castore::Node;
    use snix_castore::PathComponent;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use url::Url;

    use super::*;
    use crate::HttpClosureLimits;
    use crate::PullOptions;
    use crate::StoreBackend;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;
    use crate::import_http_cache_closure;

    fn test_keypair(name: &str, seed_byte: u8) -> (SigningKey<ed25519_dalek::SigningKey>, VerifyingKey) {
        let secret = ed25519_dalek::SigningKey::from_bytes(&[seed_byte; 32]);
        let public = secret.verifying_key();
        (SigningKey::new(name.to_string(), secret), VerifyingKey::new(name.to_string(), public))
    }

    async fn open_test_store(dir: &Path, store_dir: &str) -> StoreHandle {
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
            store_dir: store_dir.to_string(),
            base_state_dirs: Vec::new(),
            source_admission: Some(Arc::new(crate::source_admission::TestSourceAdmission)),
        })
        .await
        .unwrap()
    }

    fn make_store_path(name: &str, digest_seed: u8) -> StorePath<String> {
        let mut digest = [digest_seed; 20];
        for (idx, byte) in name.as_bytes().iter().enumerate().take(20) {
            digest[idx] ^= *byte;
        }
        StorePath::from_name_and_digest_fixed(name, digest).unwrap()
    }

    async fn ingest_file_blob(store: &StoreHandle, content: &[u8]) -> B3Digest {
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
        signing_key: Option<&SigningKey<ed25519_dalek::SigningKey>>,
    ) -> PathInfo {
        let digest = ingest_file_blob(store, content).await;
        let node = Node::File {
            digest,
            size: content.len() as u64,
            executable: false,
        };
        persist_node_pathinfo(store, name, seed, node, references, signing_key).await
    }

    async fn put_directory_path(
        store: &StoreHandle,
        name: &str,
        seed: u8,
        references: Vec<StorePath<String>>,
        signing_key: Option<&SigningKey<ed25519_dalek::SigningKey>>,
    ) -> PathInfo {
        let bin_content = b"#!/bin/sh\necho hello from app\n";
        let bin_digest = ingest_file_blob(store, bin_content).await;
        let readme_content = b"mantle nix cache test\n";
        let readme_digest = ingest_file_blob(store, readme_content).await;

        let bin_dir = Directory::try_from_iter([(PathComponent::try_from("app").unwrap(), Node::File {
            digest: bin_digest,
            size: bin_content.len() as u64,
            executable: true,
        })])
        .unwrap();
        let bin_dir_size = bin_dir.size();
        let bin_dir_digest = store.directory_service().put(bin_dir).await.unwrap();

        let root_dir = Directory::try_from_iter([
            (PathComponent::try_from("README").unwrap(), Node::File {
                digest: readme_digest,
                size: readme_content.len() as u64,
                executable: false,
            }),
            (PathComponent::try_from("bin").unwrap(), Node::Directory {
                digest: bin_dir_digest,
                size: bin_dir_size,
            }),
            (PathComponent::try_from("current").unwrap(), Node::Symlink {
                target: "bin/app".try_into().unwrap(),
            }),
        ])
        .unwrap();
        let root_dir_size = root_dir.size();
        let root_dir_digest = store.directory_service().put(root_dir).await.unwrap();

        let node = Node::Directory {
            digest: root_dir_digest,
            size: root_dir_size,
        };
        persist_node_pathinfo(store, name, seed, node, references, signing_key).await
    }

    async fn persist_node_pathinfo(
        store: &StoreHandle,
        name: &str,
        seed: u8,
        node: Node,
        references: Vec<StorePath<String>>,
        signing_key: Option<&SigningKey<ed25519_dalek::SigningKey>>,
    ) -> PathInfo {
        let mut nar_buf = Vec::new();
        store.render_nar(&node, &mut nar_buf).await.unwrap();
        let nar_sha256: [u8; 32] = Sha256::digest(&nar_buf).into();
        let nar_size = nar_buf.len() as u64;
        let store_path = make_store_path(name, seed);

        let mut signatures = Vec::new();
        if let Some(key) = signing_key {
            let store_path_ref = store_path.as_ref();
            let refs: Vec<StorePathRef<'_>> = references.iter().map(StorePath::as_ref).collect();
            let fp = nix_compat::narinfo::fingerprint_with_store_dir(
                &store_path_ref,
                &nar_sha256,
                nar_size,
                refs.iter(),
                store.store_dir(),
            );
            signatures.push(key.sign(fp.as_bytes()).to_owned());
        }

        let pi = PathInfo {
            store_path,
            node,
            references,
            nar_sha256,
            nar_size,
            signatures,
            deriver: None,
            ca: None,
        };
        store.pathinfo_service().put(pi.clone()).await.unwrap();
        pi
    }

    async fn raw_http_request(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        let mut buf = String::new();
        stream.read_to_string(&mut buf).await.unwrap();
        buf
    }

    #[tokio::test]
    async fn nix_cache_server_routes_and_strict_pull_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let store_a = Arc::new(open_test_store(&tmp.path().join("store-a"), "/nix/store").await);
        let (signing_key, verifying_key) = test_keypair("mantle-cache-1", 7);

        // Build a 2-path dependency closure: app -> lib.
        // Leave `lib` unsigned in store A so we also test dynamic signing on serve!
        let lib_pi = put_file_path(&store_a, "libfoo-1.0", 11, b"libfoo-binary-contents", vec![], None).await;
        let app_pi =
            put_directory_path(&store_a, "app-1.0", 22, vec![lib_pi.store_path.clone()], Some(&signing_key)).await;

        let log_dir = tmp.path().join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let app_hash = nixbase32::encode(app_pi.store_path.digest());
        let lib_hash = nixbase32::encode(lib_pi.store_path.digest());
        std::fs::write(log_dir.join(&app_hash), "building app-1.0...\ndone!\n").unwrap();

        let realisations_dir = tmp.path().join("realisations");
        std::fs::create_dir_all(&realisations_dir).unwrap();
        let doi_id = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef!out";
        let doi_json = format!(r#"{{"id":"{doi_id}","outPath":"/nix/store/{}"}}"#, app_pi.store_path);
        std::fs::write(realisations_dir.join(format!("{doi_id}.doi")), &doi_json).unwrap();

        let server = spawn_nix_cache_server(Arc::clone(&store_a), NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: "/nix/store".to_string(),
            priority: 25,
            compression: ServeCompression::Zstd { level: 3 },
            signing_key: Some(signing_key.clone()),
            allow_upload: false,
            upload_bearer_token: None,
            log_dir: Some(log_dir),
            realisations_dir: Some(realisations_dir),
        })
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let base = server.base_url();

        // 1. GET & HEAD /nix-cache-info
        let info_resp = client.get(format!("{base}/nix-cache-info")).send().await.unwrap();
        assert_eq!(info_resp.status(), 200);
        assert_eq!(info_resp.headers().get("content-type").unwrap().to_str().unwrap(), "text/x-nix-cache-info");
        let info_text = info_resp.text().await.unwrap();
        assert_eq!(info_text, "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 25\n");

        let info_head = client.head(format!("{base}/nix-cache-info")).send().await.unwrap();
        assert_eq!(info_head.status(), 200);
        assert_eq!(info_head.headers().get("content-length").unwrap().to_str().unwrap(), info_text.len().to_string());

        // 2. HEAD & GET /<hash>.narinfo (both pre-signed `app` and dynamically-signed `lib`)
        for (hash, pi) in [(&app_hash, &app_pi), (&lib_hash, &lib_pi)] {
            let head = client.head(format!("{base}/{hash}.narinfo")).send().await.unwrap();
            assert_eq!(head.status(), 200);
            let head_len: usize = head.headers().get("content-length").unwrap().to_str().unwrap().parse().unwrap();

            let resp = client.get(format!("{base}/{hash}.narinfo")).send().await.unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.headers().get("content-type").unwrap().to_str().unwrap(), "text/x-nix-narinfo");
            let text = resp.text().await.unwrap();
            assert_eq!(text.len(), head_len);

            let parsed = NarInfo::parse(&text).expect("served narinfo must parse");
            assert_eq!(parsed.store_path.to_owned(), pi.store_path);
            assert_eq!(parsed.compression, Some("zstd"));
            assert_eq!(parsed.nar_hash, pi.nar_sha256);
            assert_eq!(parsed.nar_size, pi.nar_size);
            assert!(parsed.url.starts_with("nar/") && parsed.url.ends_with(".nar.zst"));
            assert_eq!(parsed.signatures.len(), 1, "must not duplicate signature for key");
            let fp = parsed.fingerprint_with_store_dir("/nix/store");
            assert!(verifying_key.verify(&fp, &parsed.signatures[0]), "signature must verify");

            // 3. GET /nar/<file_hash>.nar.zst matches FileHash & FileSize, and decompresses to NarHash
            let nar_resp = client.get(format!("{base}/{}", parsed.url)).send().await.unwrap();
            assert_eq!(nar_resp.status(), 200);
            let nar_zst_bytes = nar_resp.bytes().await.unwrap();
            assert_eq!(nar_zst_bytes.len() as u64, parsed.file_size.unwrap());
            let actual_file_hash: [u8; 32] = Sha256::digest(&nar_zst_bytes).into();
            assert_eq!(actual_file_hash, parsed.file_hash.unwrap());

            let decompressed = zstd::stream::decode_all(Cursor::new(&nar_zst_bytes)).unwrap();
            assert_eq!(decompressed.len() as u64, pi.nar_size);
            let actual_nar_hash: [u8; 32] = Sha256::digest(&decompressed).into();
            assert_eq!(actual_nar_hash, pi.nar_sha256);

            // Also verify direct uncompressed GET /nar/<nar_hash>.nar
            let raw_nar_url = format!("{base}/nar/{}.nar", nixbase32::encode(&pi.nar_sha256));
            let raw_nar_resp = client.get(&raw_nar_url).send().await.unwrap();
            assert_eq!(raw_nar_resp.status(), 200);
            let raw_nar_bytes = raw_nar_resp.bytes().await.unwrap();
            assert_eq!(raw_nar_bytes.as_ref(), decompressed.as_slice());
        }

        // 4. GET /<hash>.ls JSON listing from castore (including exact narOffset)
        let ls_resp = client.get(format!("{base}/{app_hash}.ls")).send().await.unwrap();
        assert_eq!(ls_resp.status(), 200);
        assert_eq!(ls_resp.headers().get("content-type").unwrap().to_str().unwrap(), "application/json");
        let ls_text = ls_resp.text().await.unwrap();
        let parsed_listing = crate::nar_listing::NarListing::from_json_str(&ls_text).unwrap();
        assert_eq!(parsed_listing.version, 1);
        let ls_json: serde_json::Value = serde_json::from_str(&ls_text).unwrap();
        assert_eq!(ls_json["version"], 1);
        assert_eq!(ls_json["root"]["type"], "directory");
        assert_eq!(ls_json["root"]["entries"]["bin"]["type"], "directory");
        assert_eq!(ls_json["root"]["entries"]["bin"]["entries"]["app"]["type"], "regular");
        assert_eq!(ls_json["root"]["entries"]["bin"]["entries"]["app"]["executable"], true);
        assert!(
            ls_json["root"]["entries"]["bin"]["entries"]["app"]["narOffset"]
                .as_u64()
                .is_some_and(|offset| offset > 0),
            "expected positive narOffset for bin/app in {ls_text}"
        );
        assert_eq!(ls_json["root"]["entries"]["README"]["type"], "regular");
        assert!(ls_json["root"]["entries"]["README"].get("executable").is_none());
        assert!(
            ls_json["root"]["entries"]["README"]["narOffset"].as_u64().is_some_and(|offset| offset > 0),
            "expected positive narOffset for README in {ls_text}"
        );
        assert_eq!(ls_json["root"]["entries"]["current"]["type"], "symlink");
        assert_eq!(ls_json["root"]["entries"]["current"]["target"], "bin/app");

        // 5. GET /realisations/<id>.doi
        let doi_resp = client.get(format!("{base}/realisations/{doi_id}.doi")).send().await.unwrap();
        assert_eq!(doi_resp.status(), 200);
        assert_eq!(doi_resp.text().await.unwrap(), doi_json);
        let missing_doi = client.get(format!("{base}/realisations/sha256:deadbeef!out.doi")).send().await.unwrap();
        assert_eq!(missing_doi.status(), 404);

        // 6. GET /log/<hash>
        let log_resp = client.get(format!("{base}/log/{app_hash}")).send().await.unwrap();
        assert_eq!(log_resp.status(), 200);
        assert_eq!(log_resp.headers().get("content-type").unwrap().to_str().unwrap(), "text/plain; charset=utf-8");
        assert_eq!(log_resp.text().await.unwrap(), "building app-1.0...\ndone!\n");
        let missing_log = client.get(format!("{base}/log/{lib_hash}")).send().await.unwrap();
        assert_eq!(missing_log.status(), 404);

        // 7. GET /healthz
        let health_resp = client.get(format!("{base}/healthz")).send().await.unwrap();
        assert_eq!(health_resp.status(), 200);
        let health_json: serde_json::Value = health_resp.json().await.unwrap();
        assert_eq!(health_json["status"], "ok");
        assert_eq!(health_json["store_dir"], "/nix/store");
        assert_eq!(health_json["path_count"], 2);

        // 8. 404 on unknown hash
        let unknown_hash = nixbase32::encode(&[0xffu8; 20]);
        assert_eq!(client.get(format!("{base}/{unknown_hash}.narinfo")).send().await.unwrap().status(), 404);
        assert_eq!(client.get(format!("{base}/{unknown_hash}.ls")).send().await.unwrap().status(), 404);

        // 9. 400 on path traversal (raw TCP so reqwest does not normalize `..`)
        for bad_target in [
            "/../etc/passwd",
            "/nar/../../etc/passwd",
            "/log/../secret",
            "/%2e%2e/etc/passwd",
            "/realisations/../foo.doi",
        ] {
            let raw = raw_http_request(
                server.addr(),
                &format!("GET {bad_target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(raw.starts_with("HTTP/1.1 400 "), "expected 400 Bad Request for {bad_target}, got: {raw}");
        }

        // 10. Full round-trip with Mantle's own pull.rs using STRICT signature verification
        let store_b = open_test_store(&tmp.path().join("store-b"), "/nix/store").await;
        let cache_url = Url::parse(&base).unwrap();

        // First verify wrong public key is REJECTED under strict verification.
        let (_wrong_sk, wrong_vk) = test_keypair("wrong-key-1", 99);
        let wrong_key_res = import_http_cache_closure(
            &store_b,
            &cache_url,
            &app_pi.store_path,
            &PullOptions {
                trust_unsigned: false,
                trusted_public_keys: vec![wrong_vk],
            },
            HttpClosureLimits::default(),
        )
        .await;
        assert!(wrong_key_res.is_err(), "strict pull with untrusted key must fail");

        // Now pull with the real verifying key (trust_unsigned = false).
        let report = import_http_cache_closure(
            &store_b,
            &cache_url,
            &app_pi.store_path,
            &PullOptions {
                trust_unsigned: false,
                trusted_public_keys: vec![verifying_key],
            },
            HttpClosureLimits::default(),
        )
        .await
        .expect("strict pull of 2-path closure must succeed");

        assert_eq!(report.pull.imported_count, 2);
        assert_eq!(report.plan.members.len(), 2);

        // Verify both paths exist in store B and their exported files are byte-identical.
        let pulled_app = store_b
            .pathinfo_service()
            .get(*app_pi.store_path.digest())
            .await
            .unwrap()
            .expect("app PathInfo must be in store B");
        let pulled_lib = store_b
            .pathinfo_service()
            .get(*lib_pi.store_path.digest())
            .await
            .unwrap()
            .expect("lib PathInfo must be in store B");

        assert_eq!(pulled_app.nar_sha256, app_pi.nar_sha256);
        assert_eq!(pulled_lib.nar_sha256, lib_pi.nar_sha256);

        let lib_disk_path = Path::new(store_b.output_dir_str()).join(lib_pi.store_path.to_string());
        assert_eq!(std::fs::read(&lib_disk_path).unwrap(), b"libfoo-binary-contents");

        let app_disk_dir = Path::new(store_b.output_dir_str()).join(app_pi.store_path.to_string());
        assert_eq!(std::fs::read(app_disk_dir.join("bin/app")).unwrap(), b"#!/bin/sh\necho hello from app\n");
        assert_eq!(std::fs::read(app_disk_dir.join("README")).unwrap(), b"mantle nix cache test\n");
        assert_eq!(std::fs::read_link(app_disk_dir.join("current")).unwrap(), PathBuf::from("bin/app"));

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn nix_cache_server_upload_auth_and_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(&tmp.path().join("source"), "/nix/store").await;
        let server_store = Arc::new(open_test_store(&tmp.path().join("server"), "/nix/store").await);
        let (signing_key, verifying_key) = test_keypair("upload-key-1", 55);

        let uploaded_pi =
            put_file_path(&source_store, "uploaded-pkg-1.0", 33, b"uploaded payload bytes", vec![], Some(&signing_key))
                .await;
        let mut raw_nar = Vec::new();
        source_store.render_nar(&uploaded_pi.node, &mut raw_nar).await.unwrap();
        let compressed_nar = zstd::stream::encode_all(Cursor::new(&raw_nar), 3).unwrap();
        let file_hash: [u8; 32] = Sha256::digest(&compressed_nar).into();
        let nar_filename = format!("{}.nar.zst", nixbase32::encode(&file_hash));
        let store_hash = nixbase32::encode(uploaded_pi.store_path.digest());

        let mut narinfo = uploaded_pi.to_narinfo();
        let url_field = format!("nar/{nar_filename}");
        narinfo.url = &url_field;
        narinfo.compression = Some("zstd");
        narinfo.file_hash = Some(file_hash);
        narinfo.file_size = Some(compressed_nar.len() as u64);
        let narinfo_text = narinfo.to_string_with_store_dir("/nix/store");

        let client = reqwest::Client::new();

        // 1. When allow_upload = false, PUT returns 405 Method Not Allowed.
        let ro_server = spawn_nix_cache_server(Arc::clone(&server_store), NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: "/nix/store".to_string(),
            allow_upload: false,
            upload_bearer_token: Some("secret-token".to_string()),
            ..NixCacheServerConfig::default()
        })
        .await
        .unwrap();

        let ro_resp = client
            .put(format!("{}/nar/{nar_filename}", ro_server.base_url()))
            .header("Authorization", "Bearer secret-token")
            .body(compressed_nar.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(ro_resp.status(), 405);
        ro_server.shutdown().await.unwrap();

        // 2. When allow_upload = true, verify 401 without/wrong token and 200 with valid Bearer token.
        let rw_server = spawn_nix_cache_server(Arc::clone(&server_store), NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: "/nix/store".to_string(),
            allow_upload: true,
            upload_bearer_token: Some("super-secret-upload-token".to_string()),
            ..NixCacheServerConfig::default()
        })
        .await
        .unwrap();
        let base = rw_server.base_url();

        // Missing token -> 401
        let no_auth =
            client.put(format!("{base}/nar/{nar_filename}")).body(compressed_nar.clone()).send().await.unwrap();
        assert_eq!(no_auth.status(), 401);

        // Wrong token -> 401
        let bad_auth = client
            .put(format!("{base}/nar/{nar_filename}"))
            .header("Authorization", "Bearer wrong-token")
            .body(compressed_nar.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(bad_auth.status(), 401);

        // Tampered NarHash upload must be rejected with 400 and NOT ingested.
        let put_nar_ok = client
            .put(format!("{base}/nar/{nar_filename}"))
            .header("Authorization", "Bearer super-secret-upload-token")
            .body(compressed_nar.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(put_nar_ok.status(), 200);

        let tampered_narinfo = narinfo_text.replace(
            &format!("NarHash: sha256:{}", nixbase32::encode(&uploaded_pi.nar_sha256)),
            &format!("NarHash: sha256:{}", nixbase32::encode(&[0xaa; 32])),
        );
        let bad_ni = client
            .put(format!("{base}/{store_hash}.narinfo"))
            .header("Authorization", "Bearer super-secret-upload-token")
            .body(tampered_narinfo)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_ni.status(), 400);
        assert_eq!(client.get(format!("{base}/{store_hash}.narinfo")).send().await.unwrap().status(), 404);

        // Re-upload NAR + valid narinfo -> 200 and immediately queryable via GET!
        let put_nar = client
            .put(format!("{base}/nar/{nar_filename}"))
            .header("Authorization", "Bearer super-secret-upload-token")
            .body(compressed_nar.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(put_nar.status(), 200);

        let put_ni = client
            .put(format!("{base}/{store_hash}.narinfo"))
            .header("Authorization", "Bearer super-secret-upload-token")
            .body(narinfo_text)
            .send()
            .await
            .unwrap();
        assert_eq!(put_ni.status(), 200);

        // Query immediately via GET /<hash>.narinfo and verify signature + content.
        let fetched_ni = client.get(format!("{base}/{store_hash}.narinfo")).send().await.unwrap();
        assert_eq!(fetched_ni.status(), 200);
        let fetched_text = fetched_ni.text().await.unwrap();
        let parsed = NarInfo::parse(&fetched_text).unwrap();
        assert_eq!(parsed.store_path.to_owned(), uploaded_pi.store_path);
        assert_eq!(parsed.nar_hash, uploaded_pi.nar_sha256);
        let fp = parsed.fingerprint_with_store_dir("/nix/store");
        assert!(verifying_key.verify(&fp, &parsed.signatures[0]));

        // Upload and retrieve CA realisation (.doi).
        let doi_id = "sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789!out";
        let doi_body = r#"{"id":"sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789!out","outPath":"/nix/store/uploaded"}"#;
        let put_doi = client
            .put(format!("{base}/realisations/{doi_id}.doi"))
            .header("Authorization", "Bearer super-secret-upload-token")
            .body(doi_body)
            .send()
            .await
            .unwrap();
        assert_eq!(put_doi.status(), 200);

        let get_doi = client.get(format!("{base}/realisations/{doi_id}.doi")).send().await.unwrap();
        assert_eq!(get_doi.status(), 200);
        assert_eq!(get_doi.text().await.unwrap(), doi_body);

        rw_server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn nix_cache_server_uncompressed_mode_serves_none_nar() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(open_test_store(&tmp.path().join("store-none"), "/nix/store").await);
        let (signing_key, verifying_key) = test_keypair("plain-key-1", 88);

        let pi = put_file_path(&store, "plain-pkg", 44, b"plain nar content", vec![], None).await;
        let hash = nixbase32::encode(pi.store_path.digest());

        let server = spawn_nix_cache_server(Arc::clone(&store), NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: "/nix/store".to_string(),
            compression: ServeCompression::None,
            signing_key: Some(signing_key),
            ..NixCacheServerConfig::default()
        })
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let base = server.base_url();

        let ni_text = client.get(format!("{base}/{hash}.narinfo")).send().await.unwrap().text().await.unwrap();
        let parsed = NarInfo::parse(&ni_text).unwrap();
        assert_eq!(parsed.compression, None);
        assert!(parsed.url.ends_with(".nar"));
        assert_eq!(parsed.file_hash, Some(pi.nar_sha256));
        assert_eq!(parsed.file_size, Some(pi.nar_size));
        assert!(verifying_key.verify(&parsed.fingerprint_with_store_dir("/nix/store"), &parsed.signatures[0]));

        let nar_bytes = client.get(format!("{base}/{}", parsed.url)).send().await.unwrap().bytes().await.unwrap();
        assert_eq!(nar_bytes.len() as u64, pi.nar_size);
        let actual_hash: [u8; 32] = Sha256::digest(&nar_bytes).into();
        assert_eq!(actual_hash, pi.nar_sha256);

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn nix_cache_server_custom_store_dir_cold_nar_and_deriver_normalization() {
        let tmp = tempfile::tempdir().unwrap();
        let store_a = Arc::new(open_test_store(&tmp.path().join("custom-a"), "/crunch/store").await);
        let (signing_key, verifying_key) = test_keypair("crunch-key-1", 66);

        let mut pi = put_file_path(&store_a, "custom-pkg-1.0", 77, b"custom prefix bytes", vec![], None).await;
        pi.deriver = Some(StorePath::from_name_and_digest_fixed("custom-pkg-1.0.drv", [5u8; 20]).unwrap());
        store_a.pathinfo_service().put(pi.clone()).await.unwrap();

        let server = spawn_nix_cache_server(Arc::clone(&store_a), NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: "/crunch/store".to_string(),
            signing_key: Some(signing_key),
            ..NixCacheServerConfig::default()
        })
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let base = server.base_url();

        // Cold-cache direct GET /nar/<nar_sha256>.nar.zst before any .narinfo query.
        let nar_b32 = nixbase32::encode(&pi.nar_sha256);
        let cold_zst = client.get(format!("{base}/nar/{nar_b32}.nar.zst")).send().await.unwrap();
        assert_eq!(cold_zst.status(), 200);
        let decompressed = zstd::stream::decode_all(Cursor::new(cold_zst.bytes().await.unwrap())).unwrap();
        let actual_hash: [u8; 32] = Sha256::digest(&decompressed).into();
        assert_eq!(actual_hash, pi.nar_sha256);

        // Verify narinfo uses /crunch/store and does not emit `.drv.drv`.
        let hash = nixbase32::encode(pi.store_path.digest());
        let ni_text = client.get(format!("{base}/{hash}.narinfo")).send().await.unwrap().text().await.unwrap();
        assert!(ni_text.contains("StorePath: /crunch/store/"));
        assert!(!ni_text.contains(".drv.drv"), "deriver must not duplicate .drv: {ni_text}");
        let parsed = NarInfo::parse_with_store_dir(&ni_text, "/crunch/store").unwrap();
        assert_eq!(*parsed.deriver.unwrap().name(), "custom-pkg-1.0");

        // Strict pull into another /crunch/store instance.
        let store_b = open_test_store(&tmp.path().join("custom-b"), "/crunch/store").await;
        let report = import_http_cache_closure(
            &store_b,
            &Url::parse(&base).unwrap(),
            &pi.store_path,
            &PullOptions {
                trust_unsigned: false,
                trusted_public_keys: vec![verifying_key],
            },
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.pull.imported_count, 1);

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn nix_cache_server_chunked_upload_keepalive_and_fail_closed_token() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(open_test_store(&tmp.path().join("store-edge"), "/nix/store").await);

        // allow_upload = true WITHOUT upload_bearer_token must fail closed with 401.
        let no_token_server = spawn_nix_cache_server(Arc::clone(&store), NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            allow_upload: true,
            upload_bearer_token: None,
            ..NixCacheServerConfig::default()
        })
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let resp = client
            .put(format!("{}/realisations/sha256:0123!out.doi", no_token_server.base_url()))
            .header("Authorization", "Bearer anything")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        no_token_server.shutdown().await.unwrap();

        // Test keep-alive (two sequential requests on one TCP stream) + chunked PUT + Expect: 100-continue.
        let server = spawn_nix_cache_server(Arc::clone(&store), NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            allow_upload: true,
            upload_bearer_token: Some("tok-123".to_string()),
            ..NixCacheServerConfig::default()
        })
        .await
        .unwrap();

        let chunked_put = concat!(
            "PUT /realisations/sha256:abcd!out.doi HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Authorization: Bearer tok-123\r\n",
            "Expect: 100-continue\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Connection: keep-alive\r\n",
            "\r\n",
            "7\r\n",
            "{\"ok\": \r\n",
            "5\r\n",
            "true}\r\n",
            "0\r\n",
            "\r\n",
            "GET /realisations/sha256:abcd!out.doi HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Connection: close\r\n",
            "\r\n",
        );
        let raw = raw_http_request(server.addr(), chunked_put).await;
        assert!(raw.contains("HTTP/1.1 100 Continue\r\n\r\n"), "expected 100 Continue: {raw}");
        assert!(raw.contains("HTTP/1.1 200 OK"), "expected 200 OK: {raw}");
        assert!(raw.ends_with("{\"ok\": true}"), "expected persisted JSON body on keep-alive GET: {raw}");

        // Oversized request line -> 414 URI Too Long.
        let huge_path = "/".to_string() + &"a".repeat(MAX_REQUEST_LINE_BYTES + 32);
        let raw_414 = raw_http_request(
            server.addr(),
            &format!("GET {huge_path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(raw_414.starts_with("HTTP/1.1 414 "), "expected 414, got: {raw_414}");

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn nix_cache_server_direct_serve_entrypoint_graceful_shutdown() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(open_test_store(&tmp.path().join("store-direct"), "/nix/store").await);
        let (tx, rx) = oneshot::channel::<()>();

        let task = tokio::spawn(async move {
            serve_nix_cache(store, NixCacheServerConfig::default(), async move {
                let _ = rx.await;
            })
            .await
        });
        tokio::task::yield_now().await;
        tx.send(()).unwrap();
        task.await.unwrap().unwrap();
    }

    #[test]
    fn nix_cache_server_constant_time_eq_and_config_debug_redacts_secrets() {
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"secret-token", b"secret"));
        assert!(!constant_time_eq(b"", b"a"));

        let (sk, _) = test_keypair("redact-key-1", 42);
        let cfg = NixCacheServerConfig {
            signing_key: Some(sk),
            upload_bearer_token: Some("top-secret-bearer".to_string()),
            ..NixCacheServerConfig::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("top-secret-bearer"), "bearer token must be redacted in Debug");
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("redact-key-1"));
    }

    #[tokio::test]
    async fn nix_cache_server_rejects_oversized_nar_size_and_conflicting_narinfo_clobber() {
        let tmp = tempfile::tempdir().unwrap();
        let src_store = open_test_store(&tmp.path().join("src"), "/nix/store").await;
        let dst_store = Arc::new(open_test_store(&tmp.path().join("dst"), "/nix/store").await);

        let orig = put_file_path(&src_store, "immutable-pkg", 0x61, b"original-immutable-bytes", vec![], None).await;
        let mut orig_nar = Vec::new();
        src_store.render_nar(&orig.node, &mut orig_nar).await.unwrap();
        let orig_hash_part = nixbase32::encode(orig.store_path.digest());

        let token = "upload-secret-token";
        let cfg = NixCacheServerConfig {
            allow_upload: true,
            upload_bearer_token: Some(token.to_string()),
            ..NixCacheServerConfig::for_store(SocketAddr::from(([127, 0, 0, 1], 0)), &dst_store)
        };
        let server = spawn_nix_cache_server(Arc::clone(&dst_store), cfg).await.unwrap();
        let client = reqwest::Client::new();
        let base = server.base_url();

        // 1. Oversized declared NarSize (> MAX_DECOMPRESSED_NAR_UPLOAD_BYTES) rejected with 413 before
        //    decompression!
        let dummy_nar_name = format!("{orig_hash_part}-bomb.nar");
        let put_bomb_nar = client
            .put(format!("{base}/nar/{dummy_nar_name}"))
            .bearer_auth(token)
            .body(orig_nar.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(put_bomb_nar.status(), reqwest::StatusCode::OK);

        let bomb_narinfo = format!(
            "StorePath: /nix/store/{}\nURL: nar/{dummy_nar_name}\nCompression: none\nNarHash: sha256:{}\nNarSize: {}\nReferences: \n",
            orig.store_path,
            nixbase32::encode(&orig.nar_sha256),
            MAX_DECOMPRESSED_NAR_UPLOAD_BYTES + 1,
        );
        let bomb_resp = client
            .put(format!("{base}/{orig_hash_part}.narinfo"))
            .bearer_auth(token)
            .body(bomb_narinfo)
            .send()
            .await
            .unwrap();
        assert_eq!(bomb_resp.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

        // 2. Upload legitimate PathInfo successfully.
        let legit_nar_name = format!("{orig_hash_part}-legit.nar");
        assert_eq!(
            client
                .put(format!("{base}/nar/{legit_nar_name}"))
                .bearer_auth(token)
                .body(orig_nar.clone())
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );
        let legit_narinfo = format!(
            "StorePath: /nix/store/{}\nURL: nar/{legit_nar_name}\nCompression: none\nNarHash: sha256:{}\nNarSize: {}\nReferences: \n",
            orig.store_path,
            nixbase32::encode(&orig.nar_sha256),
            orig.nar_size,
        );
        assert_eq!(
            client
                .put(format!("{base}/{orig_hash_part}.narinfo"))
                .bearer_auth(token)
                .body(legit_narinfo)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );

        // 3. Attempting to clobber the same store path digest with a different NAR must return 409
        //    Conflict!
        let evil_store = open_test_store(&tmp.path().join("evil"), "/nix/store").await;
        let evil = put_file_path(&evil_store, "immutable-pkg", 0x61, b"evil-replacement-bytes!!", vec![], None).await;
        assert_eq!(evil.store_path, orig.store_path);
        assert_ne!(evil.nar_sha256, orig.nar_sha256);
        let mut evil_nar = Vec::new();
        evil_store.render_nar(&evil.node, &mut evil_nar).await.unwrap();

        let evil_nar_name = format!("{orig_hash_part}-evil.nar");
        assert_eq!(
            client
                .put(format!("{base}/nar/{evil_nar_name}"))
                .bearer_auth(token)
                .body(evil_nar)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );
        let evil_narinfo = format!(
            "StorePath: /nix/store/{}\nURL: nar/{evil_nar_name}\nCompression: none\nNarHash: sha256:{}\nNarSize: {}\nReferences: \n",
            evil.store_path,
            nixbase32::encode(&evil.nar_sha256),
            evil.nar_size,
        );
        let conflict_resp = client
            .put(format!("{base}/{orig_hash_part}.narinfo"))
            .bearer_auth(token)
            .body(evil_narinfo)
            .send()
            .await
            .unwrap();
        assert_eq!(conflict_resp.status(), reqwest::StatusCode::CONFLICT);

        // Original PathInfo must remain intact!
        let stored = dst_store.pathinfo_service().get(*orig.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(stored.nar_sha256, orig.nar_sha256);

        server.shutdown().await.unwrap();
    }
}
