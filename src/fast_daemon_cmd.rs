//! Persistent local Unix-socket daemon (`mantle fast-daemon`) serving sub-millisecond CLI
//! requests from `mantle-fast`.
//!
//! Keeps hot in memory across invocations:
//! - Memory-mapped binary `.midx` package/binary index (`locate`, `search`, `try`)
//! - Persistent local Nix daemon socket (`path-info`, `nix-store -q`, `why-depends`)
//! - Verified `(dev, ino, mtime)` NAR digest cache for immutable `/nix/store/*` roots
//! - Pooled persistent `RankedCasSession` with already-handshaked Ed25519-pinned Iroh QUIC links.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crunch_nar::CaseHackPolicy;
use crunch_nar::FilesystemNarRequest;
use crunch_nar::observe_path;
use nix_compat::nixhash::HashAlgo;

use crate::compat_shims;
use crate::direnv_fast;
use crate::errors::RunError;
use crate::nix_daemon_client::DaemonPathInfo;
use crate::nix_daemon_client::NixDaemonClient;
use crate::nix_index_db;
use crate::nix_index_midx::MidxIndex;
use crate::nix_onramp_cmd;
use crate::rust_cache_cas_cmd::RankedCasSession;
use crate::rust_cache_cas_cmd::fetch_cas_object_with_session;

const MAGIC: &[u8; 6] = b"MFST01";
const RESP_HANDLED: u8 = 0;
const RESP_EXEC_LOCAL: u8 = 1;
const RESP_FALLBACK: u8 = 2;
const MAX_REQ_STRING: usize = 1024 * 1024;
const MAX_NAR_CACHE_ENTRIES: usize = 2048;
const MAX_COMPAT_NAR_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;

struct ActiveConnGuard {
    active: Arc<AtomicUsize>,
}

impl ActiveConnGuard {
    fn try_acquire(active: &Arc<AtomicUsize>) -> Option<Self> {
        active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| (cur < MAX_CONCURRENT_CONNS).then_some(cur + 1))
            .ok()
            .map(|_| Self {
                active: Arc::clone(active),
            })
    }
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Request {
    cwd: PathBuf,
    args: Vec<String>,
    env: HashMap<String, String>,
}

enum Response {
    Handled {
        exit_code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    ExecLocal {
        program: String,
        args: Vec<String>,
        path_env: String,
    },
    Fallback,
}

#[derive(Clone)]
struct CachedNarDigest {
    dev: u64,
    ino: u64,
    mtime_secs: i64,
    sri: String,
}

type CasSessionKey = (PathBuf, String, Option<String>);

struct InMemoryDrvCache {
    index: Option<crunch_rust_cache_core::rising_tide::DrvCacheIndex>,
    payloads: Vec<String>,
}

impl InMemoryDrvCache {
    fn new() -> Self {
        Self {
            index: Some(crunch_rust_cache_core::rising_tide::DrvCacheIndex::new(
                crunch_rust_cache_core::rising_tide::MAX_DRV_CACHE_ENTRIES,
            )),
            payloads: Vec::new(),
        }
    }

    fn key_for(path: &Path, meta: &fs::Metadata) -> crunch_rust_cache_core::rising_tide::DrvStatKey {
        let h = blake3::hash(path.as_os_str().as_encoded_bytes());
        let bytes = h.as_bytes();
        let mut hi = [0_u8; 16];
        let mut lo = [0_u8; 16];
        hi.copy_from_slice(&bytes[..16]);
        lo.copy_from_slice(&bytes[16..]);
        crunch_rust_cache_core::rising_tide::DrvStatKey::new(
            u128::from_be_bytes(hi),
            u128::from_be_bytes(lo),
            meta.dev(),
            meta.ino(),
            meta.mtime(),
            meta.len(),
        )
    }

    fn get(&mut self, key: crunch_rust_cache_core::rising_tide::DrvStatKey) -> Option<String> {
        let index = self.index.take()?;
        let (next, hit) = index.lookup_and_touch(key);
        self.index = Some(next);
        hit.map(|idx| self.payloads[idx].clone())
    }

    fn put(&mut self, key: crunch_rust_cache_core::rising_tide::DrvStatKey, rendered: String) {
        let Some(index) = self.index.take() else {
            return;
        };
        let (next, outcome) = index.insert_or_replace(key);
        self.index = Some(next);
        match outcome {
            crunch_rust_cache_core::rising_tide::DrvInsertOutcome::Inserted { slot_idx } => {
                debug_assert_eq!(slot_idx, self.payloads.len());
                self.payloads.push(rendered);
            }
            crunch_rust_cache_core::rising_tide::DrvInsertOutcome::Replaced { slot_idx }
            | crunch_rust_cache_core::rising_tide::DrvInsertOutcome::EvictedLruAndInserted { slot_idx } => {
                self.payloads[slot_idx] = rendered;
            }
        }
    }
}

type DirenvCacheMap = HashMap<(PathBuf, PathBuf, String), (u64, i64, String)>;

struct DaemonState {
    midx: Mutex<Option<(PathBuf, Arc<MidxIndex>)>>,
    nix_daemon: Mutex<Option<NixDaemonClient>>,
    immutable_nar_cache: Mutex<HashMap<PathBuf, CachedNarDigest>>,
    cas_sessions: Mutex<HashMap<CasSessionKey, Arc<RankedCasSession>>>,
    direnv_cache: Mutex<DirenvCacheMap>,
    eval_cache: Mutex<crate::nix_accel_cmd::InMemoryEvalCache>,
    nickel_eval_cache: Arc<Mutex<crunch_eval::IncrementalEvalCache>>,
    nickel_projection_cache: Arc<Mutex<crate::nickel_fast_eval::ProjectionMemoryCache>>,
    nickel_stdlib_dir: Mutex<Option<PathBuf>>,
    drv_cache: Mutex<InMemoryDrvCache>,
    watch_dag: crate::build_singularity_cmd::WatchDagEngine,
    abi_cutoff_cache: crate::build_singularity_cmd::AbiCutoffCache,
    system: String,
}

impl DaemonState {
    fn new(system: String) -> Self {
        // Pre-warm the default `.midx`, local Nix daemon socket, and embedded Nickel stdlib on startup.
        let mut midx_init = None;
        if let Some(idx_path) = nix_index_db::default_nix_index_path(&system)
            && idx_path.is_file()
            && let Ok(m) = MidxIndex::open_or_build(&idx_path)
        {
            midx_init = Some((idx_path, Arc::new(m)));
        }
        let nix_daemon = NixDaemonClient::try_connect_default();
        let default_eval_disk_dir = crate::nickel_fast_eval::default_nickel_eval_cache_dir();
        let nickel_stdlib_init = crunch_eval::stdlib::stdlib_import_path().ok();
        Self {
            midx: Mutex::new(midx_init),
            nix_daemon: Mutex::new(nix_daemon),
            immutable_nar_cache: Mutex::new(HashMap::new()),
            cas_sessions: Mutex::new(HashMap::new()),
            direnv_cache: Mutex::new(HashMap::new()),
            eval_cache: Mutex::new(crate::nix_accel_cmd::InMemoryEvalCache::new()),
            nickel_eval_cache: Arc::new(Mutex::new(crunch_eval::IncrementalEvalCache::with_disk_dir(
                default_eval_disk_dir,
            ))),
            nickel_projection_cache: Arc::new(Mutex::new(crate::nickel_fast_eval::ProjectionMemoryCache::new())),
            nickel_stdlib_dir: Mutex::new(nickel_stdlib_init),
            drv_cache: Mutex::new(InMemoryDrvCache::new()),
            watch_dag: crate::build_singularity_cmd::WatchDagEngine::new(),
            abi_cutoff_cache: crate::build_singularity_cmd::AbiCutoffCache::new(),
            system,
        }
    }

    fn get_nickel_stdlib_dir(&self) -> Option<PathBuf> {
        if let Ok(guard) = self.nickel_stdlib_dir.lock()
            && let Some(path) = guard.as_ref()
            && path.join("lib.ncl").is_file()
        {
            return Some(path.clone());
        }
        let resolved = crunch_eval::stdlib::stdlib_import_path().ok()?;
        if let Ok(mut guard) = self.nickel_stdlib_dir.lock() {
            *guard = Some(resolved.clone());
        }
        Some(resolved)
    }

    fn get_midx(&self, req: &Request) -> Option<Arc<MidxIndex>> {
        let json_path = req
            .env
            .get("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(|xdg| PathBuf::from(xdg).join("mantle").join("nix-index").join(format!("{}.json", self.system)))
            .or_else(|| {
                req.env.get("HOME").filter(|v| !v.is_empty()).map(|h| {
                    PathBuf::from(h)
                        .join(".cache")
                        .join("mantle")
                        .join("nix-index")
                        .join(format!("{}.json", self.system))
                })
            })
            .or_else(|| nix_index_db::default_nix_index_path(&self.system))?;

        let mut guard = self.midx.lock().ok()?;
        if let Some((ref cached_path, ref arc)) = *guard
            && cached_path == &json_path
        {
            return Some(Arc::clone(arc));
        }
        if !json_path.is_file() {
            return None;
        }
        let loaded = Arc::new(MidxIndex::open_or_build(&json_path).ok()?);
        *guard = Some((json_path, Arc::clone(&loaded)));
        Some(loaded)
    }

    fn query_nix_daemon(&self, store_path: &str) -> Option<DaemonPathInfo> {
        let mut guard = self.nix_daemon.lock().ok()?;
        if let Some(client) = guard.as_mut() {
            match client.query_path_info(store_path) {
                Ok(info) => return info,
                Err(_) => {
                    *guard = None;
                }
            }
        }
        let mut fresh = NixDaemonClient::try_connect_default()?;
        let res = fresh.query_path_info(store_path).ok()?;
        *guard = Some(fresh);
        res
    }

    fn hash_path_cached(&self, raw_path: &Path) -> Result<String, RunError> {
        let abs = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            PathBuf::from(raw_path)
        };
        let is_immutable_store = abs.starts_with("/nix/store");
        if is_immutable_store && let Ok(meta) = fs::symlink_metadata(&abs) {
            let (dev, ino, mtime_secs) = (meta.dev(), meta.ino(), meta.mtime());
            if let Ok(cache) = self.immutable_nar_cache.lock()
                && let Some(hit) = cache.get(&abs)
                && hit.dev == dev
                && hit.ino == ino
                && hit.mtime_secs == mtime_secs
            {
                return Ok(hit.sri.clone());
            }
            let obs = observe_path(
                &abs,
                FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), MAX_COMPAT_NAR_BYTES),
            )
            .map_err(|err| RunError::Internal(format!("observing NAR for '{}': {err}", abs.display())))?;
            let sri = obs.digest.to_sri_string();
            if let Ok(mut cache) = self.immutable_nar_cache.lock() {
                if cache.len() >= MAX_NAR_CACHE_ENTRIES {
                    cache.clear();
                }
                cache.insert(abs, CachedNarDigest {
                    dev,
                    ino,
                    mtime_secs,
                    sri: sri.clone(),
                });
            }
            return Ok(sri);
        }
        let obs = observe_path(
            &abs,
            FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), MAX_COMPAT_NAR_BYTES),
        )
        .map_err(|err| RunError::Internal(format!("observing NAR for '{}': {err}", abs.display())))?;
        Ok(obs.digest.to_sri_string())
    }

    fn get_or_open_cas_session(
        &self,
        peers: &Path,
        host: &str,
        capability: Option<&str>,
    ) -> Result<Arc<RankedCasSession>, RunError> {
        let key: CasSessionKey = (peers.to_path_buf(), host.to_string(), capability.map(str::to_string));
        if let Ok(guard) = self.cas_sessions.lock()
            && let Some(existing) = guard.get(&key)
        {
            return Ok(Arc::clone(existing));
        }
        let session = Arc::new(RankedCasSession::open(peers, host, capability)?);
        if let Ok(mut guard) = self.cas_sessions.lock() {
            guard.insert(key, Arc::clone(&session));
        }
        Ok(session)
    }
}

pub(crate) fn default_fast_socket_path() -> Result<PathBuf, RunError> {
    if let Some(p) = std::env::var_os("MANTLE_FAST_SOCKET")
        && !p.is_empty()
    {
        return Ok(PathBuf::from(p));
    }
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir).join("mantle-fast.sock"));
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home).join(".cache").join("mantle").join("mantle-fast.sock"));
    }
    Err(RunError::Internal(
        "cannot determine fast-daemon socket path: MANTLE_FAST_SOCKET, XDG_RUNTIME_DIR, and HOME are all unset"
            .to_string(),
    ))
}

/// Start the blocking `mantle fast-daemon` Unix socket server with optional loopback
/// Nix binary-cache HTTP substituter backed by the pooled Ed25519 QUIC mesh.
pub(crate) fn run_fast_daemon_with_options(
    socket: Option<&Path>,
    substituter_port: Option<u16>,
    peers: Option<&Path>,
    host: Option<&str>,
) -> Result<(), RunError> {
    let sock_path = match socket {
        Some(p) => p.to_path_buf(),
        None => default_fast_socket_path()?,
    };
    if let Some(parent) = sock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("creating socket dir '{}': {err}", parent.display())))?;
        if parent != Path::new("/tmp") && parent != Path::new("/var/tmp") && parent != Path::new("/") {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }
    let listener = UnixListener::bind(&sock_path)
        .map_err(|err| RunError::Internal(format!("binding fast-daemon socket '{}': {err}", sock_path.display())))?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).map_err(|err| {
        RunError::Internal(format!("setting 0600 permissions on fast-daemon socket '{}': {err}", sock_path.display()))
    })?;
    let system = crate::shell_cmd::current_host_system();
    let state = Arc::new(DaemonState::new(system));
    eprintln!("mantle fast-daemon listening on {}", sock_path.display());

    if let Some(port) = substituter_port {
        let sub_state = Arc::clone(&state);
        let peers_path =
            peers.map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/etc/kiln/mantle-cas-peers.json"));
        let host_name = host.map(str::to_string).unwrap_or_else(hostname_best_effort);
        let _ = std::thread::Builder::new().name("mantle-substituter".to_string()).spawn(move || {
            let _ = serve_loopback_nix_substituter(port, peers_path, host_name, sub_state);
        });
    }

    let active_unix_conns = Arc::new(AtomicUsize::new(0));
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        let Some(guard) = ActiveConnGuard::try_acquire(&active_unix_conns) else {
            drop(stream);
            continue;
        };
        let state_ref = Arc::clone(&state);
        let _ = std::thread::Builder::new().name("mantle-fast-conn".to_string()).spawn(move || {
            let _guard = guard;
            let _ = handle_connection(stream, &state_ref);
        });
    }
    Ok(())
}

fn hostname_best_effort() -> String {
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

fn serve_loopback_nix_substituter(
    port: u16,
    peers_path: PathBuf,
    host_name: String,
    state: Arc<DaemonState>,
) -> io::Result<()> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
    let bound_port = listener.local_addr().map(|addr| addr.port()).unwrap_or(port);
    eprintln!("mantle loopback Nix substituter listening on http://127.0.0.1:{bound_port}");
    let active_http_conns = Arc::new(AtomicUsize::new(0));
    for incoming in listener.incoming() {
        let Ok(mut stream) = incoming else {
            continue;
        };
        let Some(guard) = ActiveConnGuard::try_acquire(&active_http_conns) else {
            let _ = write_http_simple(
                &mut stream,
                503,
                "Service Unavailable",
                "text/plain",
                b"too many concurrent connections\n",
                false,
            );
            continue;
        };
        let state_ref = Arc::clone(&state);
        let peers_ref = peers_path.clone();
        let host_ref = host_name.clone();
        let _ = std::thread::Builder::new().name("mantle-sub-req".to_string()).spawn(move || {
            let _guard = guard;
            let _ = handle_substituter_http(&mut stream, bound_port, &peers_ref, &host_ref, &state_ref);
        });
    }
    Ok(())
}

fn validate_substituter_host_header(req_str: &str, bound_port: u16) -> bool {
    let mut host_value: Option<&str> = None;
    for line in req_str.lines().skip(1) {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("host")
        {
            if host_value.is_some() {
                return false;
            }
            host_value = Some(value.trim());
        }
    }
    let Some(host) = host_value else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    let expected_ip_port = format!("127.0.0.1:{bound_port}");
    let expected_lh_port = format!("localhost:{bound_port}");
    lower == expected_ip_port || lower == expected_lh_port || lower == "127.0.0.1" || lower == "localhost"
}

fn render_substituter_narinfo(
    store_path: &str,
    obj_id: &str,
    sha256_hex: &str,
    bytes: usize,
    narinfo_raw: Option<&str>,
    sig_line: Option<&str>,
) -> String {
    if let Some(raw) = narinfo_raw {
        let mut out = String::with_capacity(raw.len() + 128);
        let mut has_inserted_url = false;
        let mut has_sig = false;
        for line in raw.lines() {
            let trimmed = line.trim_end_matches('\r');
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("URL:")
                || trimmed.starts_with("Compression:")
                || trimmed.starts_with("FileHash:")
                || trimmed.starts_with("FileSize:")
            {
                continue;
            }
            if trimmed.starts_with("Sig:") {
                has_sig = true;
            }
            out.push_str(trimmed);
            out.push('\n');
            if !has_inserted_url && trimmed.starts_with("StorePath:") {
                out.push_str(&format!("URL: nar/{obj_id}.nar\nCompression: none\n"));
                has_inserted_url = true;
            }
        }
        if !has_inserted_url {
            out.push_str(&format!("URL: nar/{obj_id}.nar\nCompression: none\n"));
        }
        if !has_sig && let Some(sig) = sig_line {
            if sig.starts_with("Sig:") {
                out.push_str(sig);
            } else {
                out.push_str("Sig: ");
                out.push_str(sig);
            }
            out.push('\n');
        }
        return out;
    }
    let mut out = format!(
        "StorePath: {store_path}\nURL: nar/{obj_id}.nar\nCompression: none\nNarHash: sha256:{sha256_hex}\nNarSize: {bytes}\n"
    );
    if let Some(sig) = sig_line {
        if sig.starts_with("Sig:") {
            out.push_str(sig);
        } else {
            out.push_str("Sig: ");
            out.push_str(sig);
        }
        out.push('\n');
    }
    out
}

fn handle_substituter_http(
    stream: &mut std::net::TcpStream,
    bound_port: u16,
    peers_path: &Path,
    host_name: &str,
    state: &DaemonState,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut req_buf = [0_u8; 4096];
    let n = stream.read(&mut req_buf)?;
    if n == 0 {
        return Ok(());
    }
    let req_str = String::from_utf8_lossy(&req_buf[..n]);
    let first_line = req_str.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    if !validate_substituter_host_header(&req_str, bound_port) {
        return write_http_simple(stream, 403, "Forbidden", "text/plain", b"forbidden host\n", method == "HEAD");
    }
    if method != "GET" && method != "HEAD" {
        return write_http_simple(
            stream,
            405,
            "Method Not Allowed",
            "text/plain",
            b"method not allowed\n",
            method == "HEAD",
        );
    }
    if path == "/nix-cache-info" {
        let info = b"StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 10\n";
        return write_http_simple(stream, 200, "OK", "text/x-nix-cache-info", info, method == "HEAD");
    }
    if let Some(hash) = path.strip_prefix('/').and_then(|s| s.strip_suffix(".narinfo"))
        && crunch_rust_cache_core::sealed_store_hash::NixStoreHash32::parse(hash).is_some()
    {
        let session = state.get_or_open_cas_session(peers_path, host_name, Some("rust-cache")).ok();
        if let Ok(summary) = crate::nix_accel_cmd::pull_through_nix_cache_to_aspen(
            hash,
            crate::nix_accel_cmd::DEFAULT_UPSTREAM_NIX_CACHE,
            peers_path,
            host_name,
            None,
            true,
            session.as_deref(),
        ) && let (Some(obj_id), Some(sha256_hex)) = (summary.blake3_object_id, summary.nar_sha256_hex)
        {
            let body = render_substituter_narinfo(
                &summary.store_path,
                &obj_id,
                &sha256_hex,
                summary.bytes,
                summary.narinfo_raw.as_deref(),
                summary.sig_line.as_deref(),
            );
            return write_http_simple(stream, 200, "OK", "text/x-nix-narinfo", body.as_bytes(), method == "HEAD");
        }
        return write_http_simple(stream, 404, "Not Found", "text/plain", b"not found\n", method == "HEAD");
    }
    if let Some(obj_hex) = path.strip_prefix("/nar/").and_then(|s| s.strip_suffix(".nar"))
        && crunch_rust_cache_core::rising_tide::validate_hex_digest_64(obj_hex.as_bytes())
        && let Ok(obj_id) = crunch_rust_cache_core::cas_http::CasObjectId::parse(obj_hex)
        && let Ok(session) = state.get_or_open_cas_session(peers_path, host_name, Some("rust-cache"))
        && let Ok((_peer, bytes)) = session.fetch_object(&obj_id)
    {
        if crunch_rust_cache_core::cas_http::verify_object_digest(&obj_id, &bytes).is_err() {
            return write_http_simple(
                stream,
                502,
                "Bad Gateway",
                "text/plain",
                b"upstream CAS digest mismatch\n",
                method == "HEAD",
            );
        }
        return write_http_simple(stream, 200, "OK", "application/x-nix-archive", &bytes, method == "HEAD");
    }
    write_http_simple(stream, 404, "Not Found", "text/plain", b"not found\n", method == "HEAD")
}

fn write_http_simple(
    stream: &mut std::net::TcpStream,
    code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> io::Result<()> {
    let header = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn handle_connection(mut stream: UnixStream, state: &DaemonState) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut budget = crunch_rust_cache_core::rising_tide::BatchFrameBudget::new();
    loop {
        let req = match read_request(&mut stream) {
            Ok(req) => req,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => return Err(err),
        };
        let approx_bytes: usize = req.args.iter().map(String::len).sum::<usize>().saturating_add(64);
        let Some(next_budget) = budget.try_admit(approx_bytes) else {
            return Ok(());
        };
        budget = next_budget;
        let resp = dispatch_request(&req, state);
        write_response(&mut stream, &resp)?;
        stream.flush()?;
    }
}

fn dispatch_request(req: &Request, state: &DaemonState) -> Response {
    let args: Vec<&str> = req.args.iter().map(String::as_str).collect();
    match args.as_slice() {
        // 1. `nix-index locate <bin>`
        ["nix-index", "locate", binary] => {
            if let Some(midx) = state.get_midx(req) {
                let matches = midx.lookup_binary(binary);
                if !matches.is_empty() {
                    let rendered = nix_index_db::render_locate_output(&matches);
                    return ok_text(rendered);
                }
            }
            match nix_index_db::lookup_binary_in_nix_index(binary, &state.system, None) {
                Ok(matches) => ok_text(nix_index_db::render_locate_output(&matches)),
                Err(err) => err_text(err.to_string()),
            }
        }
        // 2. `search <query>`
        ["search", query] => {
            if let Some(midx) = state.get_midx(req) {
                let matches = midx.search(query, 20);
                if !matches.is_empty() {
                    let mut out = String::new();
                    for m in &matches {
                        let is_local = m.store_path.as_deref().is_some_and(|sp| Path::new(sp).exists());
                        let tag = if is_local { "[local]" } else { "[index]" };
                        out.push_str(&format!("{tag}  {}  bin:{}  mantle try {}\n", m.attr, m.binary, m.attr));
                    }
                    return ok_text(out);
                }
            }
            Response::Fallback
        }
        // 3. `try <pkg> -- <cmd...>` -> EXEC_LOCAL directly in thin client (zero extra fork!)
        ["try", spec, "--", cmd, rest @ ..] => {
            let bare = spec.trim().strip_prefix("nixpkgs#").unwrap_or(spec.trim());
            let mut found_store: Option<PathBuf> = None;
            if let Some(midx) = state.get_midx(req) {
                let mut candidates = midx.lookup_binary(bare);
                if candidates.is_empty() {
                    let cmd_base = Path::new(cmd).file_name().and_then(|s| s.to_str()).unwrap_or(cmd);
                    candidates = midx.lookup_binary(cmd_base).into_iter().filter(|m| m.attr == bare).collect();
                }
                if candidates.is_empty() {
                    candidates = midx.lookup_attr(bare);
                }
                for m in candidates {
                    if let Some(sp) = m.store_path {
                        let p = PathBuf::from(&sp);
                        if p.exists() {
                            found_store = Some(p);
                            break;
                        }
                    }
                }
            }
            if let Some(store_path) = found_store {
                let bin_dir = store_path.join("bin");
                let prefix = if bin_dir.is_dir() { bin_dir } else { store_path };
                let existing_path = req.env.get("PATH").map(String::as_str).unwrap_or("");
                let new_path = if existing_path.is_empty() {
                    prefix.to_string_lossy().into_owned()
                } else {
                    format!("{}:{existing_path}", prefix.display())
                };
                return Response::ExecLocal {
                    program: (*cmd).to_string(),
                    args: rest.iter().map(|s| (*s).to_string()).collect(),
                    path_env: new_path,
                };
            }
            Response::Fallback
        }
        // 4. `compat nix flake metadata [--json] [dir]`
        ["compat", "nix", "flake", "metadata", rest @ ..] => {
            let mut is_json = false;
            let mut target: Option<&str> = None;
            for a in rest {
                match *a {
                    "--json" => is_json = true,
                    "--no-write-lock-file" | "--offline" => {}
                    s if !s.starts_with('-') => target = Some(s),
                    _ => return Response::Fallback,
                }
            }
            let dir = resolve_path(&req.cwd, target.unwrap_or("."));
            match compat_shims::render_nix_flake_metadata(&dir, is_json) {
                Ok(out) => ok_text(out),
                Err(err) => err_text(err.to_string()),
            }
        }
        // 5. `compat nix flake show [--json] [dir]`
        ["compat", "nix", "flake", "show", rest @ ..] => {
            let mut is_json = false;
            let mut target: Option<&str> = None;
            for a in rest {
                match *a {
                    "--json" => is_json = true,
                    "--no-write-lock-file" | "--offline" => {}
                    s if !s.starts_with('-') => target = Some(s),
                    _ => return Response::Fallback,
                }
            }
            let dir = resolve_path(&req.cwd, target.unwrap_or("."));
            match compat_shims::render_nix_flake_show(&dir, is_json) {
                Ok(out) => ok_text(out),
                Err(_) => Response::Fallback,
            }
        }
        // 6. `compat nix hash path <path>`
        ["compat", "nix", "hash", "path", target] if !target.starts_with('-') => {
            let path = resolve_path(&req.cwd, target);
            match state.hash_path_cached(&path) {
                Ok(sri) => ok_text(format!("{sri}\n")),
                Err(err) => err_text(err.to_string()),
            }
        }
        // 7. `compat nix path-info --json <path>`
        ["compat", "nix", "path-info", "--json", target] if !target.starts_with('-') => {
            if let Some(info) = state.query_nix_daemon(target) {
                let mut map = serde_json::Map::new();
                map.insert(
                    (*target).to_string(),
                    serde_json::json!({
                        "path": target,
                        "narHash": info.nar_hash_sri,
                        "narSize": info.nar_size,
                        "references": info.references,
                        "signatures": info.signatures,
                        "valid": true,
                    }),
                );
                if let Ok(rendered) = serde_json::to_string(&serde_json::Value::Object(map)) {
                    return ok_text(format!("{rendered}\n"));
                }
            }
            Response::Fallback
        }
        // 8. `compat nix-store -q --references <path>`
        ["compat", "nix-store", "-q", "--references", target] if !target.starts_with('-') => {
            if let Some(info) = state.query_nix_daemon(target) {
                let mut out = String::new();
                for r in info.references {
                    out.push_str(&r);
                    out.push('\n');
                }
                return ok_text(out);
            }
            Response::Fallback
        }
        // 9. `compat nix why-depends <root> <target>`
        ["compat", "nix", "why-depends", root_raw, target_raw] => {
            let root = fs::canonicalize(root_raw).unwrap_or_else(|_| PathBuf::from(root_raw));
            let target = fs::canonicalize(target_raw).unwrap_or_else(|_| PathBuf::from(target_raw));
            let root_str = root.to_string_lossy().into_owned();
            let target_str = target.to_string_lossy().into_owned();
            let mut queue: VecDeque<String> = VecDeque::new();
            let mut parent: BTreeMap<String, Option<String>> = BTreeMap::new();
            queue.push_back(root_str.clone());
            parent.insert(root_str.clone(), None);
            let mut is_found = root_str == target_str;
            while !is_found && let Some(cur) = queue.pop_front() {
                if parent.len() >= 10_000 {
                    break;
                }
                let refs = match state.query_nix_daemon(&cur) {
                    Some(info) => info.references,
                    None => compat_shims::scan_local_store_references(Path::new(&cur)).unwrap_or_default(),
                };
                for next in refs {
                    if parent.contains_key(&next) {
                        continue;
                    }
                    parent.insert(next.clone(), Some(cur.clone()));
                    if next == target_str {
                        is_found = true;
                        break;
                    }
                    queue.push_back(next);
                }
            }
            if !is_found {
                return ok_text(format!("'{root_str}' does not depend on '{target_str}'\n"));
            }
            let max_chain = parent.len().max(1);
            let mut chain = Vec::with_capacity(max_chain);
            let mut cursor = Some(target_str);
            while let Some(node) = cursor {
                if chain.len() >= max_chain {
                    break;
                }
                chain.push(node.clone());
                cursor = parent.get(&node).cloned().flatten();
            }
            chain.reverse();
            let mut out = String::new();
            for (idx, step) in chain.iter().enumerate() {
                if idx > 0 {
                    out.push_str("└───");
                }
                out.push_str(step);
                out.push('\n');
            }
            ok_text(out)
        }
        // 10. `compat nix derivation show <drv...>` (Verus-verified `DrvCacheIndex` for immutable `/nix/store/*.drv`)
        ["compat", "nix", "derivation", "show", rest @ ..] if !rest.is_empty() => {
            if rest.len() == 1 && rest[0].starts_with("/nix/store/") && rest[0].ends_with(".drv") {
                let drv_path = Path::new(rest[0]);
                if let Ok(meta) = fs::metadata(drv_path) {
                    let key = InMemoryDrvCache::key_for(drv_path, &meta);
                    if let Ok(mut cache) = state.drv_cache.lock()
                        && let Some(hit) = cache.get(key)
                    {
                        return ok_text(hit);
                    }
                    let os_args: Vec<OsString> = rest.iter().map(OsString::from).collect();
                    return match nix_onramp_cmd::render_compat_nix_derivation_show(&os_args) {
                        Ok(out) => {
                            if let Ok(mut cache) = state.drv_cache.lock() {
                                cache.put(key, out.clone());
                            }
                            ok_text(out)
                        }
                        Err(err) => err_text(err.to_string()),
                    };
                }
            }
            let os_args: Vec<OsString> = rest.iter().map(OsString::from).collect();
            match nix_onramp_cmd::render_compat_nix_derivation_show(&os_args) {
                Ok(out) => ok_text(out),
                Err(err) => err_text(err.to_string()),
            }
        }
        // 11. `direnv export --format <fmt> --from-flake-lock <lock>`
        ["direnv", "export", "--format", fmt_str, "--from-flake-lock", lock_raw] => {
            let lock_path = resolve_path(&req.cwd, lock_raw);
            if let Ok(meta) = fs::metadata(&lock_path) {
                let key = (req.cwd.clone(), lock_path.clone(), (*fmt_str).to_string());
                let mtime_secs = meta.mtime();
                let len = meta.len();
                if let Ok(cache) = state.direnv_cache.lock()
                    && let Some((c_len, c_mtime, c_out)) = cache.get(&key)
                    && *c_len == len
                    && *c_mtime == mtime_secs
                {
                    return ok_text(c_out.clone());
                }
                if let Ok(fmt) = fmt_str.parse::<direnv_fast::DirenvShellFormat>() {
                    let cfg = direnv_fast::DirenvFastCacheConfig::from_env();
                    let extra = vec![format!("--from-flake-lock={}", lock_path.display())];
                    if let Ok(res) = direnv_fast::direnv_export_cached(&req.cwd, fmt, None, &extra, &cfg, || {
                        Err(RunError::Internal("cache miss".into()))
                    }) {
                        if let Ok(mut cache) = state.direnv_cache.lock() {
                            cache.insert(key, (len, mtime_secs, res.output.clone()));
                        }
                        return ok_text(res.output);
                    }
                }
            }
            Response::Fallback
        }
        // 12. `rust-cache cas-fetch --peers <p> --host <h> --object <o> --out <out>`
        ["rust-cache", "cas-fetch", rest @ ..] => {
            let mut peers: Option<&str> = None;
            let mut host: Option<&str> = None;
            let mut object: Option<&str> = None;
            let mut out: Option<&str> = None;
            let mut capability: Option<&str> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--peers" if i + 1 < rest.len() => {
                        peers = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--host" if i + 1 < rest.len() => {
                        host = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--object" if i + 1 < rest.len() => {
                        object = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--out" if i + 1 < rest.len() => {
                        out = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--capability" if i + 1 < rest.len() => {
                        capability = Some(rest[i + 1]);
                        i += 2;
                    }
                    _ => return Response::Fallback,
                }
            }
            let (Some(peers), Some(host), Some(object), Some(out)) = (peers, host, object, out) else {
                return Response::Fallback;
            };
            let peers_path = resolve_path(&req.cwd, peers);
            let out_path = resolve_path(&req.cwd, out);
            match state.get_or_open_cas_session(&peers_path, host, capability) {
                Ok(session) => match fetch_cas_object_with_session(&session, object, &out_path) {
                    Ok(summary) => match serde_json::to_string(&summary) {
                        Ok(line) => ok_text(format!("{line}\n")),
                        Err(err) => err_text(err.to_string()),
                    },
                    Err(err) => err_text(err.to_string()),
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 13. `compat nix eval ...` (Verus-verified content-addressed Nix-eval cache)
        ["compat", "nix", "eval", rest @ ..] => {
            let owned: Vec<String> = rest.iter().map(|s| (*s).to_string()).collect();
            match crate::nix_accel_cmd::eval_nix_cached(&req.cwd, &owned, Some(&state.eval_cache), None) {
                Ok(res) => Response::Handled {
                    exit_code: res.exit_code,
                    stdout: res.stdout,
                    stderr: res.stderr,
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 14. `rust-cache cas-pull-through --store-hash <h> --peers <p> --host <host> ...`
        ["rust-cache", "cas-pull-through", rest @ ..] => {
            let mut store_hash: Option<&str> = None;
            let mut peers: Option<&str> = None;
            let mut host: Option<&str> = None;
            let mut upstream: &str = crate::nix_accel_cmd::DEFAULT_UPSTREAM_NIX_CACHE;
            let mut out: Option<&str> = None;
            let mut is_skip_local_store = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--store-hash" if i + 1 < rest.len() => {
                        store_hash = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--peers" if i + 1 < rest.len() => {
                        peers = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--host" if i + 1 < rest.len() => {
                        host = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--upstream" if i + 1 < rest.len() => {
                        upstream = rest[i + 1];
                        i += 2;
                    }
                    "--out" if i + 1 < rest.len() => {
                        out = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--skip-local-store" => {
                        is_skip_local_store = true;
                        i += 1;
                    }
                    _ => return Response::Fallback,
                }
            }
            let (Some(store_hash), Some(peers), Some(host)) = (store_hash, peers, host) else {
                return Response::Fallback;
            };
            let peers_path = resolve_path(&req.cwd, peers);
            let out_path = out.map(|p| resolve_path(&req.cwd, p));
            let session = state.get_or_open_cas_session(&peers_path, host, Some("rust-cache")).ok();
            match crate::nix_accel_cmd::pull_through_nix_cache_to_aspen(
                store_hash,
                upstream,
                &peers_path,
                host,
                out_path.as_deref(),
                is_skip_local_store,
                session.as_deref(),
            ) {
                Ok(summary) => match serde_json::to_string(&summary) {
                    Ok(line) => ok_text(format!("{line}\n")),
                    Err(err) => err_text(err.to_string()),
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 15. `direnv export --format <fmt>` (cold-flake auto-lock + instant cached replay)
        ["direnv", "export", "--format", fmt_str] => {
            if let Ok(fmt) = fmt_str.parse::<direnv_fast::DirenvShellFormat>() {
                let cfg = direnv_fast::DirenvFastCacheConfig::from_env();
                let res = direnv_fast::direnv_export_cached(&req.cwd, fmt, None, &[], &cfg, || {
                    let host_env = crate::shell_cmd::snapshot_host_env_fast();
                    if let Some(rendered) = direnv_fast::try_export_native_mantle_devshell(&req.cwd, &host_env, fmt)? {
                        return Ok(rendered);
                    }
                    let Some(lock) = crate::nix_accel_cmd::ensure_cold_flake_devshell_autolock(
                        &req.cwd,
                        None,
                        &state.system,
                        false,
                    )?
                    else {
                        return Err(RunError::Internal("no cold flake devshell found".into()));
                    };
                    direnv_fast::render_sidecar_for_shell(&lock.sidecar, &host_env, fmt)
                });
                if let Ok(exported) = res {
                    return ok_text(exported.output);
                }
            }
            Response::Fallback
        }
        // 16. `rust-cache rustc-wrap [--peers <p>] [--host <h>] [--skip-local-cache] -- <rustc> <args...>`
        ["rust-cache", "rustc-wrap", rest @ ..] => {
            let mut peers: Option<&str> = None;
            let mut host: Option<&str> = None;
            let mut is_skip_local_cache = false;
            let mut i = 0usize;
            let mut cmd_start: Option<usize> = None;
            while i < rest.len() {
                match rest[i] {
                    "--" => {
                        cmd_start = Some(i + 1);
                        break;
                    }
                    "--peers" if i + 1 < rest.len() => {
                        peers = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--host" if i + 1 < rest.len() => {
                        host = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--skip-local-cache" => {
                        is_skip_local_cache = true;
                        i += 1;
                    }
                    _ => {
                        cmd_start = Some(i);
                        break;
                    }
                }
            }
            let Some(start) = cmd_start else {
                return Response::Fallback;
            };
            let cmd_slice = &rest[start..];
            let Some((rustc_bin, rustc_args)) = cmd_slice.split_first() else {
                return Response::Fallback;
            };
            let owned_args: Vec<String> = rustc_args.iter().map(|s| (*s).to_string()).collect();
            let peers_path = peers.map(|p| resolve_path(&req.cwd, p));
            let session = peers_path
                .as_deref()
                .zip(host)
                .and_then(|(p, h)| state.get_or_open_cas_session(p, h, Some("rust-cache")).ok());
            match crate::nix_accel_cmd::run_rustc_fleet_wrap(
                &req.cwd,
                rustc_bin,
                &owned_args,
                peers_path.as_deref(),
                host,
                session.as_deref(),
                is_skip_local_cache,
            ) {
                Ok(res) => Response::Handled {
                    exit_code: res.exit_code,
                    stdout: res.stdout,
                    stderr: res.stderr,
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 17. `watch query <root> [--force-full]` (in-memory Linux inotify zero-stat DAG)
        ["watch", "query", rest @ ..] => {
            let mut root: Option<&str> = None;
            let mut is_force_full = false;
            for a in rest {
                match *a {
                    "--force-full" => is_force_full = true,
                    s if !s.starts_with('-') && root.is_none() => root = Some(s),
                    _ => return Response::Fallback,
                }
            }
            let Some(root_raw) = root else {
                return Response::Fallback;
            };
            let root_path = resolve_path(&req.cwd, root_raw);
            match state.watch_dag.query_root(&root_path, is_force_full) {
                Ok(summary) => match serde_json::to_string(&summary) {
                    Ok(line) => ok_text(format!("{line}\n")),
                    Err(err) => err_text(err.to_string()),
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 18. `rust-cache abi-cutoff --key <k> --file <path> [--salt <s>]`
        ["rust-cache", "abi-cutoff", rest @ ..] => {
            let mut key: Option<&str> = None;
            let mut file: Option<&str> = None;
            let mut salt = "";
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--key" if i + 1 < rest.len() => {
                        key = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--file" if i + 1 < rest.len() => {
                        file = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--salt" if i + 1 < rest.len() => {
                        salt = rest[i + 1];
                        i += 2;
                    }
                    _ => return Response::Fallback,
                }
            }
            let (Some(key), Some(file)) = (key, file) else {
                return Response::Fallback;
            };
            let file_path = resolve_path(&req.cwd, file);
            match crate::build_singularity_cmd::run_abi_cutoff_check(
                key,
                &file_path,
                salt,
                Some(&state.abi_cutoff_cache.entries),
            ) {
                Ok(summary) => match serde_json::to_string(&summary) {
                    Ok(line) => ok_text(format!("{line}\n")),
                    Err(err) => err_text(err.to_string()),
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 19. `rust-cache materialize --src <dir> --dst <dir> [--immutable] [--deferred]`
        ["rust-cache", "materialize", rest @ ..] => {
            let mut src: Option<&str> = None;
            let mut dst: Option<&str> = None;
            let mut is_immutable = false;
            let mut is_deferred = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--src" if i + 1 < rest.len() => {
                        src = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--dst" if i + 1 < rest.len() => {
                        dst = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--immutable" => {
                        is_immutable = true;
                        i += 1;
                    }
                    "--deferred" => {
                        is_deferred = true;
                        i += 1;
                    }
                    _ => return Response::Fallback,
                }
            }
            let (Some(src), Some(dst)) = (src, dst) else {
                return Response::Fallback;
            };
            let src_path = resolve_path(&req.cwd, src);
            let dst_path = resolve_path(&req.cwd, dst);
            match crate::build_singularity_cmd::materialize_tree_zero_copy(
                &src_path,
                &dst_path,
                is_immutable,
                is_deferred,
            ) {
                Ok(summary) => match serde_json::to_string(&summary) {
                    Ok(line) => ok_text(format!("{line}\n")),
                    Err(err) => err_text(err.to_string()),
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 20. `rust-cache cdc-sync --file <path> --key <k> --peers <p> --host <h>`
        ["rust-cache", "cdc-sync", rest @ ..] => {
            let mut file: Option<&str> = None;
            let mut key: Option<&str> = None;
            let mut peers: Option<&str> = None;
            let mut host: Option<&str> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--file" if i + 1 < rest.len() => {
                        file = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--key" if i + 1 < rest.len() => {
                        key = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--peers" if i + 1 < rest.len() => {
                        peers = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--host" if i + 1 < rest.len() => {
                        host = Some(rest[i + 1]);
                        i += 2;
                    }
                    _ => return Response::Fallback,
                }
            }
            let (Some(file), Some(key), Some(peers), Some(host)) = (file, key, peers, host) else {
                return Response::Fallback;
            };
            let file_path = resolve_path(&req.cwd, file);
            let peers_path = resolve_path(&req.cwd, peers);
            let session = state.get_or_open_cas_session(&peers_path, host, Some("rust-cache")).ok();
            match crate::fleet_exec_cmd::run_cdc_delta_sync(&file_path, key, &peers_path, host, session.as_deref()) {
                Ok(summary) => match serde_json::to_string(&summary) {
                    Ok(line) => ok_text(format!("{line}\n")),
                    Err(err) => err_text(err.to_string()),
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 21. `rust-cache cdc-hydrate --key <k> --out <path> --peers <p> --host <h>`
        ["rust-cache", "cdc-hydrate", rest @ ..] => {
            let mut key: Option<&str> = None;
            let mut out: Option<&str> = None;
            let mut peers: Option<&str> = None;
            let mut host: Option<&str> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--key" if i + 1 < rest.len() => {
                        key = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--out" if i + 1 < rest.len() => {
                        out = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--peers" if i + 1 < rest.len() => {
                        peers = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--host" if i + 1 < rest.len() => {
                        host = Some(rest[i + 1]);
                        i += 2;
                    }
                    _ => return Response::Fallback,
                }
            }
            let (Some(key), Some(out), Some(peers), Some(host)) = (key, out, peers, host) else {
                return Response::Fallback;
            };
            let out_path = resolve_path(&req.cwd, out);
            let peers_path = resolve_path(&req.cwd, peers);
            let session = state.get_or_open_cas_session(&peers_path, host, Some("rust-cache")).ok();
            match crate::fleet_exec_cmd::run_cdc_delta_hydrate(key, &out_path, &peers_path, host, session.as_deref()) {
                Ok(summary) => match serde_json::to_string(&summary) {
                    Ok(line) => ok_text(format!("{line}\n")),
                    Err(err) => err_text(err.to_string()),
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 22. `rust-cache fleet-build --workspace <dir> --out-dir <dir> [--rustc <bin>] [--peers <p>] [--host <h>]
        //     [--skip-local-cache] [--abi-cutoff] [--pipelined] [--no-sandbox] [--remote-exec]`
        ["rust-cache", "fleet-build", rest @ ..] => {
            let mut workspace: Option<&str> = None;
            let mut out_dir: Option<&str> = None;
            let mut rustc_bin = "rustc";
            let mut peers: Option<&str> = None;
            let mut host: Option<&str> = None;
            let mut is_skip_local_cache = false;
            let mut is_abi_cutoff = false;
            let mut is_pipelined = false;
            let mut is_no_sandbox = false;
            let mut is_remote_exec = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--workspace" if i + 1 < rest.len() => {
                        workspace = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--out-dir" if i + 1 < rest.len() => {
                        out_dir = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--rustc" if i + 1 < rest.len() => {
                        rustc_bin = rest[i + 1];
                        i += 2;
                    }
                    "--peers" if i + 1 < rest.len() => {
                        peers = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--host" if i + 1 < rest.len() => {
                        host = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--skip-local-cache" => {
                        is_skip_local_cache = true;
                        i += 1;
                    }
                    "--abi-cutoff" => {
                        is_abi_cutoff = true;
                        i += 1;
                    }
                    "--pipelined" => {
                        is_pipelined = true;
                        i += 1;
                    }
                    "--no-sandbox" => {
                        is_no_sandbox = true;
                        i += 1;
                    }
                    "--remote-exec" => {
                        is_remote_exec = true;
                        i += 1;
                    }
                    _ => return Response::Fallback,
                }
            }
            let (Some(workspace), Some(out_dir)) = (workspace, out_dir) else {
                return Response::Fallback;
            };
            let ws_path = resolve_path(&req.cwd, workspace);
            let out_path = resolve_path(&req.cwd, out_dir);
            let peers_path = peers.map(|p| resolve_path(&req.cwd, p));
            let session = peers_path
                .as_deref()
                .zip(host)
                .and_then(|(p, h)| state.get_or_open_cas_session(p, h, Some("rust-cache")).ok());
            match crate::fleet_exec_cmd::run_fleet_workspace_build(crate::fleet_exec_cmd::FleetBuildOptions {
                workspace_dir: &ws_path,
                rustc_bin,
                peers: peers_path.as_deref(),
                host,
                existing_session: session.as_deref(),
                skip_local_cache: is_skip_local_cache,
                abi_cutoff: is_abi_cutoff,
                pipelined: is_pipelined,
                out_dir: &out_path,
                hermetic_sandbox: !is_no_sandbox,
                remote_exec: is_remote_exec,
            }) {
                Ok(summary) => match serde_json::to_string(&summary) {
                    Ok(line) => ok_text(format!("{line}\n")),
                    Err(err) => err_text(err.to_string()),
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 23. `rust-cache repro-verify --workspace <dir> --out-dir <dir> [--rustc <bin>] [--no-sandbox] [--peers <p>]
        //     [--host <h>]`
        ["rust-cache", "repro-verify", rest @ ..] => {
            let mut workspace: Option<&str> = None;
            let mut out_dir: Option<&str> = None;
            let mut rustc_bin = "rustc";
            let mut is_no_sandbox = false;
            let mut peers: Option<&str> = None;
            let mut host: Option<&str> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--workspace" if i + 1 < rest.len() => {
                        workspace = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--out-dir" if i + 1 < rest.len() => {
                        out_dir = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--rustc" if i + 1 < rest.len() => {
                        rustc_bin = rest[i + 1];
                        i += 2;
                    }
                    "--no-sandbox" => {
                        is_no_sandbox = true;
                        i += 1;
                    }
                    "--peers" if i + 1 < rest.len() => {
                        peers = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--host" if i + 1 < rest.len() => {
                        host = Some(rest[i + 1]);
                        i += 2;
                    }
                    _ => return Response::Fallback,
                }
            }
            let (Some(workspace), Some(out_dir)) = (workspace, out_dir) else {
                return Response::Fallback;
            };
            let ws_path = resolve_path(&req.cwd, workspace);
            let out_path = resolve_path(&req.cwd, out_dir);
            let peers_path = peers.map(|p| resolve_path(&req.cwd, p));
            let session = peers_path
                .as_deref()
                .zip(host)
                .and_then(|(p, h)| state.get_or_open_cas_session(p, h, Some("rust-cache")).ok());
            match crate::fleet_exec_cmd::run_repro_verify(
                &ws_path,
                rustc_bin,
                &out_path,
                !is_no_sandbox,
                peers_path.as_deref(),
                host,
                session.as_deref(),
            ) {
                Ok(summary) => match serde_json::to_string(&summary) {
                    Ok(line) => ok_text(format!("{line}\n")),
                    Err(err) => err_text(err.to_string()),
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 24. `rust-cache cargo-accel --workspace <dir> [--peers <p>] [--host <h>] [--skip-local-cache] --
        //     <cargo_args...>`
        ["rust-cache", "cargo-accel", rest @ ..] => {
            let mut workspace: Option<&str> = None;
            let mut peers: Option<&str> = None;
            let mut host: Option<&str> = None;
            let mut is_skip_local_cache = false;
            let mut i = 0usize;
            let mut cmd_start: Option<usize> = None;
            while i < rest.len() {
                match rest[i] {
                    "--" => {
                        cmd_start = Some(i + 1);
                        break;
                    }
                    "--workspace" if i + 1 < rest.len() => {
                        workspace = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--peers" if i + 1 < rest.len() => {
                        peers = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--host" if i + 1 < rest.len() => {
                        host = Some(rest[i + 1]);
                        i += 2;
                    }
                    "--skip-local-cache" => {
                        is_skip_local_cache = true;
                        i += 1;
                    }
                    _ => {
                        cmd_start = Some(i);
                        break;
                    }
                }
            }
            let (Some(workspace), Some(start)) = (workspace, cmd_start) else {
                return Response::Fallback;
            };
            let cargo_args: Vec<String> = rest[start..].iter().map(|s| (*s).to_string()).collect();
            if cargo_args.is_empty() {
                return Response::Fallback;
            }
            let ws_path = resolve_path(&req.cwd, workspace);
            let peers_path = peers.map(|p| resolve_path(&req.cwd, p));
            let mantle_bin = req
                .env
                .get("MANTLE_BIN")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::current_exe().ok())
                .unwrap_or_else(|| PathBuf::from("mantle"));
            match crate::fleet_exec_cmd::run_cargo_accel(
                &ws_path,
                &cargo_args,
                peers_path.as_deref(),
                host,
                is_skip_local_cache,
                &mantle_bin,
            ) {
                Ok(summary) => match serde_json::to_string(&summary) {
                    Ok(line) => Response::Handled {
                        exit_code: summary.exit_code,
                        stdout: format!("{line}\n").into_bytes(),
                        stderr: Vec::new(),
                    },
                    Err(err) => err_text(err.to_string()),
                },
                Err(err) => err_text(err.to_string()),
            }
        }
        // 25. `eval <FILE> [--field ...] [--fields ...] [-I/--import-path ...] [--allow-root ...] [--cache-dir ...]
        //     [--no-cache] [--peers <p> --host <h>] [--receipt]`
        ["eval", rest @ ..] => dispatch_nickel_fast_eval(req, rest, state),
        _ => Response::Fallback,
    }
}

fn dispatch_nickel_fast_eval(req: &Request, rest: &[&str], state: &DaemonState) -> Response {
    let mut file_raw: Option<&str> = None;
    let mut field: Option<&str> = None;
    let mut fields: Vec<String> = Vec::with_capacity(rest.len());
    let mut import_paths: Vec<PathBuf> = Vec::with_capacity(rest.len());
    let mut allow_roots: Vec<PathBuf> = Vec::with_capacity(rest.len());
    let mut cache_dir: Option<PathBuf> = None;
    let mut is_no_cache = false;
    let mut peers: Option<PathBuf> = None;
    let mut host: Option<&str> = None;
    let mut is_receipt = false;

    let mut i = 0usize;
    while i < rest.len() {
        let arg = rest[i];
        if arg == "--field" && i + 1 < rest.len() {
            field = Some(rest[i + 1]);
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--field=") {
            field = Some(val);
            i += 1;
        } else if arg == "--fields" && i + 1 < rest.len() {
            fields.push(rest[i + 1].to_string());
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--fields=") {
            fields.push(val.to_string());
            i += 1;
        } else if (arg == "-I" || arg == "--import-path") && i + 1 < rest.len() {
            import_paths.push(resolve_path(&req.cwd, rest[i + 1]));
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--import-path=") {
            import_paths.push(resolve_path(&req.cwd, val));
            i += 1;
        } else if arg == "--allow-root" && i + 1 < rest.len() {
            allow_roots.push(resolve_path(&req.cwd, rest[i + 1]));
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--allow-root=") {
            allow_roots.push(resolve_path(&req.cwd, val));
            i += 1;
        } else if arg == "--cache-dir" && i + 1 < rest.len() {
            cache_dir = Some(resolve_path(&req.cwd, rest[i + 1]));
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--cache-dir=") {
            cache_dir = Some(resolve_path(&req.cwd, val));
            i += 1;
        } else if arg == "--no-cache" {
            is_no_cache = true;
            i += 1;
        } else if arg == "--peers" && i + 1 < rest.len() {
            peers = Some(resolve_path(&req.cwd, rest[i + 1]));
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--peers=") {
            peers = Some(resolve_path(&req.cwd, val));
            i += 1;
        } else if arg == "--host" && i + 1 < rest.len() {
            host = Some(rest[i + 1]);
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--host=") {
            host = Some(val);
            i += 1;
        } else if arg == "--receipt" {
            is_receipt = true;
            i += 1;
        } else if !arg.starts_with('-') && file_raw.is_none() {
            file_raw = Some(arg);
            i += 1;
        } else {
            return Response::Fallback;
        }
    }

    let Some(raw_file) = file_raw else {
        return Response::Fallback;
    };
    let file_path = resolve_path(&req.cwd, raw_file);
    let pooled_session = peers
        .as_deref()
        .zip(host)
        .and_then(|(p, h)| state.get_or_open_cas_session(p, h, Some("rust-cache")).ok());
    let stdlib_dir = state.get_nickel_stdlib_dir();

    let eval_request = crate::nickel_fast_eval::NickelFastEvalRequest {
        file: &file_path,
        field,
        fields: &fields,
        import_paths: &import_paths,
        allow_roots: &allow_roots,
        cache_dir: cache_dir.as_deref(),
        is_no_cache,
        peers: peers.as_deref(),
        host,
        is_receipt,
        stdlib_dir_override: stdlib_dir.as_deref(),
        ram_cache: Some(&state.nickel_eval_cache),
        projection_ram_cache: Some(&state.nickel_projection_cache),
        existing_cas_session: pooled_session.as_deref(),
    };

    match crate::nickel_fast_eval::eval_nickel_fast(&eval_request) {
        Ok(result) => match result.render_stdout(&file_path, is_receipt) {
            Ok(rendered) => ok_text(rendered),
            Err(err) => err_text(err.to_string()),
        },
        Err(RunError::Eval(msg)) => Response::Handled {
            exit_code: 2,
            stdout: Vec::new(),
            stderr: format!("{msg}\n").into_bytes(),
        },
        Err(err) => err_text(err.to_string()),
    }
}

fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

fn ok_text(s: String) -> Response {
    Response::Handled {
        exit_code: 0,
        stdout: s.into_bytes(),
        stderr: Vec::new(),
    }
}

fn err_text(s: String) -> Response {
    Response::Handled {
        exit_code: 1,
        stdout: Vec::new(),
        stderr: format!("{s}\n").into_bytes(),
    }
}

fn read_u32<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_bytes<R: Read>(r: &mut R) -> io::Result<Vec<u8>> {
    let len = read_u32(r)? as usize;
    if len > MAX_REQ_STRING {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "request field too large"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn read_request<R: Read>(r: &mut R) -> io::Result<Request> {
    let mut magic = [0u8; 6];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad mantle-fast magic"));
    }
    let cwd = PathBuf::from(OsString::from_vec(read_bytes(r)?));
    let argc = read_u32(r)? as usize;
    if argc > 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too many args"));
    }
    let mut args = Vec::with_capacity(argc);
    for _ in 0..argc {
        let b = read_bytes(r)?;
        args.push(String::from_utf8_lossy(&b).into_owned());
    }
    let envc = read_u32(r)? as usize;
    if envc > 128 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too many env pairs"));
    }
    let mut env = HashMap::with_capacity(envc);
    for _ in 0..envc {
        let k = String::from_utf8_lossy(&read_bytes(r)?).into_owned();
        let v = String::from_utf8_lossy(&read_bytes(r)?).into_owned();
        env.insert(k, v);
    }
    Ok(Request { cwd, args, env })
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(out, u32::try_from(bytes.len()).unwrap_or(u32::MAX));
    out.extend_from_slice(bytes);
}

fn write_response<W: Write>(w: &mut W, resp: &Response) -> io::Result<()> {
    let mut out = Vec::with_capacity(256);
    match resp {
        Response::Handled {
            exit_code,
            stdout,
            stderr,
        } => {
            out.push(RESP_HANDLED);
            out.extend_from_slice(&exit_code.to_le_bytes());
            put_bytes(&mut out, stdout);
            put_bytes(&mut out, stderr);
        }
        Response::ExecLocal {
            program,
            args,
            path_env,
        } => {
            out.push(RESP_EXEC_LOCAL);
            put_bytes(&mut out, program.as_bytes());
            put_u32(&mut out, u32::try_from(args.len()).unwrap_or(0));
            for a in args {
                put_bytes(&mut out, a.as_bytes());
            }
            put_bytes(&mut out, path_env.as_bytes());
        }
        Response::Fallback => {
            out.push(RESP_FALLBACK);
        }
    }
    w.write_all(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_daemon_eval_serves_warm_ram_hit_memory_and_field_projection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path().join("cache");
        let entry = dir.path().join("rpc.ncl");
        fs::write(&entry, "{ pkg = { name = \"mantle\", fast = true }, count = 7 }\n").expect("write rpc.ncl");

        let state = DaemonState::new("x86_64-linux".to_string());
        let req_full = Request {
            cwd: dir.path().to_path_buf(),
            args: vec![
                "eval".to_string(),
                "rpc.ncl".to_string(),
                "--cache-dir".to_string(),
                cache_dir.display().to_string(),
                "--receipt".to_string(),
            ],
            env: HashMap::new(),
        };

        let first = dispatch_request(&req_full, &state);
        let first_json: serde_json::Value = match first {
            Response::Handled { exit_code, stdout, .. } => {
                assert_eq!(exit_code, 0);
                serde_json::from_slice(&stdout).expect("valid receipt JSON")
            }
            _ => panic!("expected Handled response for first eval"),
        };
        assert_eq!(first_json["schema"], "mantle.nickel-eval-receipt.v1");
        assert_eq!(first_json["nickel_subprocesses"], 0);
        assert_eq!(first_json["value"]["count"], 7);

        let second = dispatch_request(&req_full, &state);
        let second_json: serde_json::Value = match second {
            Response::Handled { exit_code, stdout, .. } => {
                assert_eq!(exit_code, 0);
                serde_json::from_slice(&stdout).expect("valid receipt JSON")
            }
            _ => panic!("expected Handled response for warm eval"),
        };
        assert_eq!(second_json["cache_status"], "hit_memory");
        assert_eq!(second_json["value"], first_json["value"]);

        let req_field = Request {
            cwd: dir.path().to_path_buf(),
            args: vec![
                "eval".to_string(),
                "rpc.ncl".to_string(),
                "--field".to_string(),
                "pkg.name".to_string(),
                "--cache-dir".to_string(),
                cache_dir.display().to_string(),
                "--receipt".to_string(),
            ],
            env: HashMap::new(),
        };
        let f1 = dispatch_request(&req_field, &state);
        let f1_json: serde_json::Value = match f1 {
            Response::Handled { exit_code, stdout, .. } => {
                assert_eq!(exit_code, 0);
                serde_json::from_slice(&stdout).expect("valid field receipt")
            }
            _ => panic!("expected Handled response for first field eval"),
        };
        assert_eq!(f1_json["value"], "mantle");

        let f2 = dispatch_request(&req_field, &state);
        let f2_json: serde_json::Value = match f2 {
            Response::Handled { exit_code, stdout, .. } => {
                assert_eq!(exit_code, 0);
                serde_json::from_slice(&stdout).expect("valid warm field receipt")
            }
            _ => panic!("expected Handled response for warm field eval"),
        };
        assert_eq!(f2_json["cache_status"], "hit_memory");
        assert_eq!(f2_json["value"], "mantle");
    }
}
