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
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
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

struct DaemonState {
    midx: Mutex<Option<(PathBuf, Arc<MidxIndex>)>>,
    nix_daemon: Mutex<Option<NixDaemonClient>>,
    immutable_nar_cache: Mutex<HashMap<PathBuf, CachedNarDigest>>,
    cas_sessions: Mutex<HashMap<CasSessionKey, Arc<RankedCasSession>>>,
    direnv_cache: Mutex<HashMap<(PathBuf, PathBuf, String), (u64, i64, String)>>,
    eval_cache: Mutex<crate::nix_accel_cmd::InMemoryEvalCache>,
    system: String,
}

impl DaemonState {
    fn new(system: String) -> Self {
        // Pre-warm the default `.midx` and local Nix daemon socket on startup.
        let mut midx_init = None;
        if let Some(idx_path) = nix_index_db::default_nix_index_path(&system)
            && idx_path.is_file()
            && let Ok(m) = MidxIndex::open_or_build(&idx_path)
        {
            midx_init = Some((idx_path, Arc::new(m)));
        }
        let nix_daemon = NixDaemonClient::try_connect_default();
        Self {
            midx: Mutex::new(midx_init),
            nix_daemon: Mutex::new(nix_daemon),
            immutable_nar_cache: Mutex::new(HashMap::new()),
            cas_sessions: Mutex::new(HashMap::new()),
            direnv_cache: Mutex::new(HashMap::new()),
            eval_cache: Mutex::new(crate::nix_accel_cmd::InMemoryEvalCache::new()),
            system,
        }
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

pub(crate) fn default_fast_socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("MANTLE_FAST_SOCKET")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("mantle-fast.sock");
    }
    PathBuf::from("/tmp/mantle-fast.sock")
}

/// Start the blocking `mantle fast-daemon` Unix socket server.
pub(crate) fn run_fast_daemon(socket: Option<&Path>) -> Result<(), RunError> {
    let sock_path = socket.map(Path::to_path_buf).unwrap_or_else(default_fast_socket_path);
    if let Some(parent) = sock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("creating socket dir '{}': {err}", parent.display())))?;
    }
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }
    let listener = UnixListener::bind(&sock_path)
        .map_err(|err| RunError::Internal(format!("binding fast-daemon socket '{}': {err}", sock_path.display())))?;
    let system = crate::shell_cmd::current_host_system();
    let state = Arc::new(DaemonState::new(system));
    eprintln!("mantle fast-daemon listening on {}", sock_path.display());

    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        let state_ref = Arc::clone(&state);
        let _ = std::thread::Builder::new().name("mantle-fast-conn".to_string()).spawn(move || {
            let _ = handle_connection(stream, &state_ref);
        });
    }
    Ok(())
}

fn handle_connection(mut stream: UnixStream, state: &DaemonState) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let req = read_request(&mut stream)?;
    let resp = dispatch_request(&req, state);
    write_response(&mut stream, &resp)?;
    stream.flush()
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
                        let badge = m.store_path.as_deref().is_some_and(|sp| Path::new(sp).exists());
                        let tag = if badge { "[local]" } else { "[index]" };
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
            let mut json = false;
            let mut target: Option<&str> = None;
            for a in rest {
                match *a {
                    "--json" => json = true,
                    "--no-write-lock-file" | "--offline" => {}
                    s if !s.starts_with('-') => target = Some(s),
                    _ => return Response::Fallback,
                }
            }
            let dir = resolve_path(&req.cwd, target.unwrap_or("."));
            match compat_shims::render_nix_flake_metadata(&dir, json) {
                Ok(out) => ok_text(out),
                Err(err) => err_text(err.to_string()),
            }
        }
        // 5. `compat nix flake show [--json] [dir]`
        ["compat", "nix", "flake", "show", rest @ ..] => {
            let mut json = false;
            let mut target: Option<&str> = None;
            for a in rest {
                match *a {
                    "--json" => json = true,
                    "--no-write-lock-file" | "--offline" => {}
                    s if !s.starts_with('-') => target = Some(s),
                    _ => return Response::Fallback,
                }
            }
            let dir = resolve_path(&req.cwd, target.unwrap_or("."));
            match compat_shims::render_nix_flake_show(&dir, json) {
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
            let mut found = root_str == target_str;
            while !found && let Some(cur) = queue.pop_front() {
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
                        found = true;
                        break;
                    }
                    queue.push_back(next);
                }
            }
            if !found {
                return ok_text(format!("'{root_str}' does not depend on '{target_str}'\n"));
            }
            let mut chain = Vec::new();
            let mut cursor = Some(target_str);
            while let Some(node) = cursor {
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
        // 10. `compat nix derivation show <drv...>`
        ["compat", "nix", "derivation", "show", rest @ ..] if !rest.is_empty() => {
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
            let mut skip_local_store = false;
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
                        skip_local_store = true;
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
                skip_local_store,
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
                    let Some(lock) = crate::nix_accel_cmd::ensure_cold_flake_devshell_autolock(
                        &req.cwd,
                        None,
                        &state.system,
                        false,
                    )?
                    else {
                        return Err(RunError::Internal("no cold flake devshell found".into()));
                    };
                    let host_env = crate::shell_cmd::snapshot_host_env_fast();
                    direnv_fast::render_sidecar_for_shell(&lock.sidecar, &host_env, fmt)
                });
                if let Ok(exported) = res {
                    return ok_text(exported.output);
                }
            }
            Response::Fallback
        }
        _ => Response::Fallback,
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
