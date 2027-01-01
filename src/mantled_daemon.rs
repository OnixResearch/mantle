//! Frontier Pillars #1 & #2: Unified always-on `mantled` daemon with real Linux
//! `inotify` DICE file watching, Unix-socket JSON-RPC, and zero-`BUILD`-file
//! native Cargo workspace `.rmeta`-pipelined builds with early cutoff.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crunch_build::chunk_affinity::BuildPlacementDemand;
use crunch_build::chunk_affinity::PlacementDecision;
use crunch_build::chunk_affinity::PlacementError;
use crunch_build::chunk_affinity::RemoteBuilderProfile;
use crunch_build::chunk_affinity::score_builder_placement;
use crunch_build::jobserver::JobserverError;
use crunch_build::jobserver::JobserverMode;
use crunch_build::jobserver::JobserverPool;
use crunch_build::jobserver::MAX_JOBSERVER_SLOTS;
use crunch_build::jobserver::SHARED_GROUP_FIFO_PERMISSIONS;
use crunch_build::scheduling::GlobalAdmissionRequest;
use crunch_build::scheduling::GlobalBuildScheduler;
use crunch_build::scheduling::GlobalSchedulerLimits;
use crunch_build::scheduling::GlobalSchedulerSnapshot;
use crunch_build::scheduling::OperatorPolicyClass;
use crunch_build::scheduling::ScheduledSlotLease;
use crunch_build::scheduling::WorkKind;
use data_encoding::HEXLOWER;
use ed25519_dalek::SigningKey;
use mantle_dice::CommitReport;
use mantle_dice::DiceEngine;
use mantle_dice::DiceKey;
use rand::RngCore;
use serde::Deserialize;
use serde::Serialize;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;

use crate::binary_provenance_verify::MantleProvenanceClaims;
use crate::binary_provenance_verify::SLSA_PROVENANCE_SCHEMA_V2;
use crate::binary_provenance_verify::compute_elf_load_segments_blake3;
use crate::binary_provenance_verify::resolve_deterministic_built_at_unix_s;
use crate::binary_provenance_verify::sign_provenance_claims;
use crate::binary_provenance_verify::stamp_signed_provenance_on_elf;
use crate::errors::RunError;
use crate::graph_query_ide::BuildTargetGraph;
use crate::graph_query_ide::BuildTraceRecorder;
use crate::graph_query_ide::CriticalPathReport;
use crate::graph_query_ide::TraceSpan;
use crate::graph_query_ide::TraceSpanCategory;
use crate::graph_query_ide::eval_graph_query;
use crate::rust_pipelining::FullPipelinedBuildReport;
use crate::rust_pipelining::PipelinedBuildGraph;
use crate::rust_pipelining::PipelinedCrateSpec;
use crate::rust_pipelining::RmetaEarlyCutoffReport;
use crate::rust_pipelining::execute_full_pipelined_rust_build;
use crate::rust_pipelining::execute_pipelined_rust_with_early_cutoff;
use crate::rust_pipelining::plan_pipelined_rust_graph;
use crate::rust_pipelining::refresh_pipelined_binary_sidecar;
use crate::sandbox_profile_hash::compute_sandbox_profile_hash;
use crate::sandbox_profile_hash::detect_current_sandbox_profile;

const MANIFEST_NAME: &str = "Cargo.toml";
const DEFAULT_EDITION: &str = "2015";
const MANTLED_VERSION: &str = env!("CARGO_PKG_VERSION");
const MANTLED_SNAPSHOT_VERSION: u32 = 1;
const MAX_CLEAN_BUILD_CACHE_ENTRIES: usize = 16;
const MAX_TRACKED_WORKSPACES: usize = 32;
const RPC_BUF_READER_CAPACITY: usize = 4096;
const MAX_RPC_LINE_BYTES: usize = 1024 * 1024;
const MAX_CONCURRENT_RPC_CONNECTIONS: usize = 128;
const RPC_LINE_READ_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_SOCKET_MODE: u32 = 0o600;
const DEFAULT_SCHEDULER_MAX_MEMORY_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// Environment variable overriding daemon-wide concurrent local build slots in
/// [`GlobalBuildScheduler`].
pub const ENV_GLOBAL_SCHEDULER_MAX_JOBS: &str = "MANTLE_GLOBAL_SCHEDULER_MAX_JOBS";
/// Environment variable specifying the shared host-wide POSIX FIFO jobserver path (`0o660`)
/// exposed via `MAKEFLAGS=--jobserver-auth=fifo:<path>`.
pub const ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO: &str = "MANTLE_GLOBAL_SCHEDULER_JOBSERVER_FIFO";
/// Environment variable enabling (`1`/`true`, default) or disabling (`0`/`false`)
/// `chunk_affinity` remote builder placement.
pub const ENV_CHUNK_AFFINITY_ENABLED: &str = "MANTLE_CHUNK_AFFINITY_ENABLED";

fn default_enable_jobserver() -> bool {
    true
}

fn default_chunk_affinity_enabled() -> bool {
    true
}

static SNAPSHOT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn internal(msg: impl Into<String>) -> RunError {
    RunError::Internal(msg.into())
}

// ---------------------------------------------------------------------------
// Pillar #1a: Real Linux inotify DICE watcher
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
const INOTIFY_WATCH_MASK: u32 = libc::IN_CLOSE_WRITE
    | libc::IN_MOVED_TO
    | libc::IN_MOVED_FROM
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MODIFY
    | libc::IN_ATTRIB;

#[cfg(target_os = "linux")]
fn should_skip_watch_dir(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
        name == "target"
            || name == ".git"
            || name == ".cas"
            || name == "node_modules"
            || name == ".direnv"
            || name.starts_with("_out")
    })
}

#[cfg(target_os = "linux")]
fn hash_file_streaming(path: &Path) -> std::io::Result<[u8; 32]> {
    use std::io::Read as _;
    let mut file = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Event-driven Linux `inotify` watcher that hashes ONLY kernel-reported touched
/// files with BLAKE3 (zero tree walks) and commits ONLY real content changes
/// into a [`DiceEngine`].
pub struct InotifyDiceWatcher {
    #[cfg(target_os = "linux")]
    fd: std::os::fd::RawFd,
    watch_dirs: BTreeMap<i32, Arc<Path>>,
    dir_to_wd: BTreeMap<Arc<Path>, i32>,
    ignored_dirs: BTreeSet<PathBuf>,
    known_digests: BTreeMap<PathBuf, [u8; 32]>,
}

impl InotifyDiceWatcher {
    /// Creates a new non-blocking, close-on-exec Linux `inotify` watcher.
    #[cfg(target_os = "linux")]
    pub fn new() -> Result<Self, RunError> {
        // SAFETY: `inotify_init1` takes only flag bits and returns a new fd or -1.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(internal(format!("inotify_init1 failed: {}", std::io::Error::last_os_error())));
        }
        Ok(Self {
            fd,
            watch_dirs: BTreeMap::new(),
            dir_to_wd: BTreeMap::new(),
            ignored_dirs: BTreeSet::new(),
            known_digests: BTreeMap::new(),
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn new() -> Result<Self, RunError> {
        Err(internal("InotifyDiceWatcher requires Linux"))
    }

    /// Marks `dir` as an ignored output subtree so build outputs do not get watched
    /// or trigger false `inotify` invalidations.
    pub fn ignore_dir(&mut self, dir: impl AsRef<Path>) {
        let canonical = fs::canonicalize(dir.as_ref()).unwrap_or_else(|_| dir.as_ref().to_path_buf());
        self.ignored_dirs.insert(canonical);
    }

    #[cfg(target_os = "linux")]
    fn is_ignored_path(&self, path: &Path) -> bool {
        self.ignored_dirs.iter().any(|ignored| path.starts_with(ignored))
    }

    /// Registers `dir` (and its non-`target`/non-`.git` subdirectories) with
    /// `inotify_add_watch` and records initial BLAKE3 digests of existing files
    /// so mtime-only `touch` events produce zero DICE epoch bumps.
    #[cfg(target_os = "linux")]
    pub fn watch_dir(&mut self, dir: impl AsRef<Path>) -> Result<(), RunError> {
        let root = fs::canonicalize(dir.as_ref())
            .map_err(|e| internal(format!("canonicalize {}: {e}", dir.as_ref().display())))?;
        if !root.is_dir() {
            return Err(internal(format!("watch_dir target is not a directory: {}", root.display())));
        }
        self.watch_dir_recursive(&root, None)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn watch_dir(&mut self, _dir: impl AsRef<Path>) -> Result<(), RunError> {
        Err(internal("InotifyDiceWatcher requires Linux"))
    }

    /// Registers `dir` recursively and seeds all existing regular files into
    /// `engine` in a single DICE commit batch.
    #[cfg(target_os = "linux")]
    pub fn watch_dir_and_seed(&mut self, dir: impl AsRef<Path>, engine: &DiceEngine) -> Result<CommitReport, RunError> {
        let root = fs::canonicalize(dir.as_ref())
            .map_err(|e| internal(format!("canonicalize {}: {e}", dir.as_ref().display())))?;
        if !root.is_dir() {
            return Err(internal(format!("watch_dir target is not a directory: {}", root.display())));
        }
        let mut initial_batch = Vec::new();
        self.watch_dir_recursive(&root, Some(&mut initial_batch))?;
        if initial_batch.is_empty() {
            return Ok(CommitReport {
                epoch: engine.epoch(),
                changed: Vec::new(),
            });
        }
        Ok(engine.commit_changes(initial_batch))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn watch_dir_and_seed(
        &mut self,
        _dir: impl AsRef<Path>,
        _engine: &DiceEngine,
    ) -> Result<CommitReport, RunError> {
        Err(internal("InotifyDiceWatcher requires Linux"))
    }

    /// Currently watched canonical directories.
    pub fn watched_dirs(&self) -> Vec<PathBuf> {
        self.dir_to_wd.keys().map(|p| p.to_path_buf()).collect()
    }

    #[cfg(target_os = "linux")]
    fn add_single_watch(&mut self, dir: &Path) -> Result<(), RunError> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        if self.dir_to_wd.contains_key(dir) {
            return Ok(());
        }
        let c_path = CString::new(dir.as_os_str().as_bytes())
            .map_err(|e| internal(format!("invalid watch path {}: {e}", dir.display())))?;
        // SAFETY: `self.fd` is a valid inotify fd and `c_path` is a valid NUL-terminated string.
        let wd = unsafe { libc::inotify_add_watch(self.fd, c_path.as_ptr(), INOTIFY_WATCH_MASK) };
        if wd < 0 {
            return Err(internal(format!(
                "inotify_add_watch({}) failed: {}",
                dir.display(),
                std::io::Error::last_os_error()
            )));
        }
        let shared: Arc<Path> = Arc::from(dir);
        self.watch_dirs.insert(wd, Arc::clone(&shared));
        self.dir_to_wd.insert(shared, wd);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn watch_dir_recursive(
        &mut self,
        dir: &Path,
        mut seed_batch: Option<&mut Vec<(DiceKey, Vec<u8>)>>,
    ) -> Result<(), RunError> {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(current) = stack.pop() {
            if self.is_ignored_path(&current) {
                continue;
            }
            self.add_single_watch(&current)?;
            let entries =
                fs::read_dir(&current).map_err(|e| internal(format!("read_dir {}: {e}", current.display())))?;
            for entry in entries {
                let entry = entry.map_err(|e| internal(format!("read_dir entry {}: {e}", current.display())))?;
                let path = entry.path();
                let ft = entry.file_type().map_err(|e| internal(format!("file_type {}: {e}", path.display())))?;
                if ft.is_dir() {
                    if !should_skip_watch_dir(&path) && !self.is_ignored_path(&path) {
                        stack.push(path);
                    }
                } else if ft.is_file() {
                    if let Some(batch) = seed_batch.as_deref_mut() {
                        let bytes = fs::read(&path).map_err(|e| internal(format!("read {}: {e}", path.display())))?;
                        let digest = *blake3::hash(&bytes).as_bytes();
                        self.known_digests.insert(path.clone(), digest);
                        batch.push((DiceKey::FileContent(path), bytes));
                    } else {
                        let digest = hash_file_streaming(&path)
                            .map_err(|e| internal(format!("read {}: {e}", path.display())))?;
                        self.known_digests.insert(path, digest);
                    }
                }
            }
        }
        Ok(())
    }

    /// Drains all pending `inotify` events from the kernel fd, hashes ONLY the
    /// touched files with BLAKE3 (zero tree walks), and commits ONLY real content
    /// changes into `engine`.
    ///
    /// - An mtime-only `touch` produces 0 `DiceEngine` epoch bumps.
    /// - A real content edit invalidates the exact `DiceKey::FileContent(path)`.
    #[cfg(target_os = "linux")]
    pub fn drain_events_into_dice(&mut self, engine: &DiceEngine) -> Result<CommitReport, RunError> {
        self.drain_events_internal(engine, true)
    }

    /// Low-RSS variant for `mantled`: hashes touched files with streaming BLAKE3
    /// and commits only the 32-byte digest into `DiceEngine` (never retaining full
    /// file contents in daemon RAM).
    #[cfg(target_os = "linux")]
    fn drain_events_digest_only(&mut self, engine: &DiceEngine) -> Result<CommitReport, RunError> {
        self.drain_events_internal(engine, false)
    }

    #[cfg(not(target_os = "linux"))]
    fn drain_events_digest_only(&mut self, _engine: &DiceEngine) -> Result<CommitReport, RunError> {
        Err(internal("InotifyDiceWatcher requires Linux"))
    }

    #[cfg(target_os = "linux")]
    fn drain_events_internal(&mut self, engine: &DiceEngine, store_full_bytes: bool) -> Result<CommitReport, RunError> {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let mut touched_files: BTreeSet<PathBuf> = BTreeSet::new();
        let mut new_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        // 8-byte aligned 4096-byte buffer (exceeds `align_of::<libc::inotify_event>()`).
        let mut aligned_buf = [0u64; 512];
        let buf_len = std::mem::size_of_val(&aligned_buf);
        let header_size = std::mem::size_of::<libc::inotify_event>();

        loop {
            // SAFETY: `self.fd` is a valid non-blocking inotify fd; `aligned_buf` is writable for `buf_len`
            // bytes.
            let n = unsafe { libc::read(self.fd, aligned_buf.as_mut_ptr().cast::<libc::c_void>(), buf_len) };
            if n == 0 {
                break;
            }
            if n < 0 {
                let err = std::io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => break,
                    Some(code) if code == libc::EINTR => continue,
                    _ => return Err(internal(format!("inotify read failed: {err}"))),
                }
            }

            let bytes_read = usize::try_from(n).unwrap_or(0);
            // SAFETY: `aligned_buf` holds `bytes_read` initialized bytes from `libc::read`.
            let raw_bytes: &[u8] = unsafe { std::slice::from_raw_parts(aligned_buf.as_ptr().cast::<u8>(), bytes_read) };

            let mut offset = 0usize;
            while offset + header_size <= bytes_read {
                // SAFETY: `offset + header_size <= bytes_read` guarantees a full `inotify_event` header is in
                // bounds.
                let event =
                    unsafe { std::ptr::read_unaligned(raw_bytes.as_ptr().add(offset).cast::<libc::inotify_event>()) };
                let name_len = usize::try_from(event.len).unwrap_or(0);
                let name_start = offset + header_size;
                let name_end = (name_start.saturating_add(name_len)).min(bytes_read);
                offset = name_end;

                if name_len == 0 {
                    continue;
                }
                let name_slice = &raw_bytes[name_start..name_end];
                let nul_pos = name_slice.iter().position(|&b| b == 0).unwrap_or(name_slice.len());
                let name_bytes = &name_slice[..nul_pos];
                if name_bytes.is_empty() {
                    continue;
                }
                let Some(dir) = self.watch_dirs.get(&event.wd) else {
                    continue;
                };
                let full_path = dir.join(OsStr::from_bytes(name_bytes));
                if self.is_ignored_path(&full_path) {
                    continue;
                }
                let is_dir = (event.mask & libc::IN_ISDIR) != 0;
                if is_dir {
                    let is_created = (event.mask & (libc::IN_CREATE | libc::IN_MOVED_TO)) != 0;
                    if is_created && !should_skip_watch_dir(&full_path) && full_path.is_dir() {
                        new_dirs.insert(full_path);
                    }
                } else {
                    touched_files.insert(full_path);
                }
            }
        }

        let mut changes: Vec<(DiceKey, Vec<u8>)> = Vec::new();
        for new_dir in new_dirs {
            if store_full_bytes {
                let _ = self.watch_dir_recursive(&new_dir, Some(&mut changes));
            } else {
                let _ = self.watch_dir_recursive(&new_dir, None);
                changes.push((DiceKey::FileContent(new_dir), Vec::new()));
            }
        }

        for path in touched_files {
            if path.is_file() {
                if store_full_bytes {
                    let Ok(bytes) = fs::read(&path) else {
                        continue;
                    };
                    let new_hash = *blake3::hash(&bytes).as_bytes();
                    if self.known_digests.get(&path).is_some_and(|prev| prev == &new_hash) {
                        continue;
                    }
                    self.known_digests.insert(path.clone(), new_hash);
                    changes.push((DiceKey::FileContent(path), bytes));
                } else {
                    let Ok(new_hash) = hash_file_streaming(&path) else {
                        continue;
                    };
                    if self.known_digests.get(&path).is_some_and(|prev| prev == &new_hash) {
                        continue;
                    }
                    self.known_digests.insert(path.clone(), new_hash);
                    changes.push((DiceKey::FileContent(path), new_hash.to_vec()));
                }
            } else if !path.exists() && self.known_digests.remove(&path).is_some() {
                changes.push((DiceKey::FileContent(path), Vec::new()));
            }
        }

        if changes.is_empty() {
            return Ok(CommitReport {
                epoch: engine.epoch(),
                changed: Vec::new(),
            });
        }
        Ok(engine.commit_changes(changes))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn drain_events_into_dice(&mut self, _engine: &DiceEngine) -> Result<CommitReport, RunError> {
        Err(internal("InotifyDiceWatcher requires Linux"))
    }
}

#[cfg(target_os = "linux")]
impl Drop for InotifyDiceWatcher {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: `self.fd` is exclusively owned by `self` and closed once on drop.
            unsafe {
                let _ = libc::close(self.fd);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pillar #2: Zero-BUILD-file native Cargo workspace lowering & execution
// ---------------------------------------------------------------------------

fn normalize_rel(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(c) => parts.push(c.to_string_lossy().into_owned()),
            Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    parts.join("/")
}

fn read_toml(path: &Path) -> Result<toml::Table, RunError> {
    let text = fs::read_to_string(path).map_err(|e| internal(format!("read {}: {e}", path.display())))?;
    text.parse::<toml::Table>().map_err(|e| internal(format!("parse {}: {e}", path.display())))
}

fn str_of<'a>(table: &'a toml::Table, key: &str) -> Option<&'a str> {
    table.get(key).and_then(toml::Value::as_str)
}

fn table_of<'a>(table: &'a toml::Table, key: &str) -> Option<&'a toml::Table> {
    table.get(key).and_then(toml::Value::as_table)
}

fn expand_workspace_members(root: &Path, ws: &toml::Table) -> Result<Vec<String>, RunError> {
    let list = |key: &str| -> Vec<String> {
        ws.get(key)
            .and_then(toml::Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| normalize_rel(Path::new(s)))).collect())
            .unwrap_or_default()
    };
    let excluded: BTreeSet<String> = list("exclude").into_iter().collect();
    let mut dirs = BTreeSet::new();
    for raw in ws
        .get("members")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
    {
        if let Some(parent) = raw.strip_suffix("/*") {
            let base = root.join(parent);
            let entries = fs::read_dir(&base).map_err(|e| internal(format!("read_dir {}: {e}", base.display())))?;
            for entry in entries.flatten() {
                let rel = normalize_rel(&Path::new(parent).join(entry.file_name()));
                if entry.path().join(MANIFEST_NAME).is_file() {
                    dirs.insert(rel);
                }
            }
        } else {
            dirs.insert(normalize_rel(Path::new(raw)));
        }
    }
    Ok(dirs.into_iter().filter(|d| !excluded.contains(d)).collect())
}

fn dep_tables<'a>(manifest: &'a toml::Table, section: &str) -> Vec<&'a toml::Table> {
    let mut tables: Vec<&toml::Table> = table_of(manifest, section).into_iter().collect();
    if let Some(targets) = table_of(manifest, "target") {
        for cfg in targets.values().filter_map(toml::Value::as_table) {
            tables.extend(table_of(cfg, section));
        }
    }
    tables
}

fn collect_workspace_dep_dirs(tables: &[&toml::Table], ws_deps: Option<&toml::Table>, member_dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    for table in tables {
        for (key, spec) in *table {
            let Some(spec) = spec.as_table() else { continue };
            let dir = if let Some(p) = str_of(spec, "path") {
                Some(normalize_rel(&Path::new(member_dir).join(p)))
            } else if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                ws_deps
                    .and_then(|w| table_of(w, key))
                    .and_then(|w| str_of(w, "path"))
                    .map(|p| normalize_rel(Path::new(p)))
            } else {
                None
            };
            if let Some(d) = dir {
                out.push(d);
            }
        }
    }
    out
}

struct ScannedCargoMember {
    dir: String,
    package_name: String,
    edition: String,
    lib_crate_name: Option<String>,
    lib_root: Option<PathBuf>,
    bin_crate_name: Option<String>,
    bin_root: Option<PathBuf>,
    dep_dirs: Vec<String>,
}

/// Scans an untouched Cargo workspace (`Cargo.toml` members + member `Cargo.toml`s
/// directly, zero Cargo lock contention, zero `BUILD` files, zero `flake.nix`)
/// and lowers it into [`PipelinedCrateSpec`]s ready for `.rmeta`-pipelined execution.
pub fn synthesize_cargo_workspace_pipelined_specs(workspace_root: &Path) -> Result<Vec<PipelinedCrateSpec>, RunError> {
    let root = fs::canonicalize(workspace_root)
        .map_err(|e| internal(format!("canonicalize {}: {e}", workspace_root.display())))?;
    let root_manifest = read_toml(&root.join(MANIFEST_NAME))?;
    let ws = table_of(&root_manifest, "workspace");
    let ws_deps = ws.and_then(|w| table_of(w, "dependencies"));
    let ws_pkg = ws.and_then(|w| table_of(w, "package"));

    let mut dirs: Vec<String> = Vec::new();
    if root_manifest.contains_key("package") {
        dirs.push(String::new());
    }
    if let Some(ws_table) = ws {
        dirs.extend(expand_workspace_members(&root, ws_table)?);
    }
    if dirs.is_empty() {
        return Err(internal(format!("no Cargo packages or workspace members found in {}", root.display())));
    }

    let mut scanned = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let member_root = if dir.is_empty() { root.clone() } else { root.join(&dir) };
        let manifest_path = member_root.join(MANIFEST_NAME);
        let manifest = if dir.is_empty() {
            root_manifest.clone()
        } else {
            read_toml(&manifest_path)?
        };
        let Some(pkg) = table_of(&manifest, "package") else {
            continue;
        };
        let package_name = str_of(pkg, "name")
            .ok_or_else(|| internal(format!("{}: missing package.name", manifest_path.display())))?
            .to_string();
        let edition = match pkg.get("edition") {
            Some(toml::Value::String(s)) => s.clone(),
            Some(toml::Value::Table(t)) if t.get("workspace").and_then(toml::Value::as_bool) == Some(true) => {
                ws_pkg.and_then(|w| str_of(w, "edition")).unwrap_or(DEFAULT_EDITION).to_string()
            }
            _ => DEFAULT_EDITION.to_string(),
        };

        let lib_table = table_of(&manifest, "lib");
        let lib_rel = lib_table
            .and_then(|l| str_of(l, "path"))
            .map_or_else(|| "src/lib.rs".to_string(), |p| normalize_rel(Path::new(p)));
        let lib_path = member_root.join(&lib_rel);
        let (lib_crate_name, lib_root) = if lib_path.is_file() {
            let cname = lib_table.and_then(|l| str_of(l, "name")).unwrap_or(&package_name).replace('-', "_");
            (Some(cname), Some(lib_path))
        } else {
            (None, None)
        };

        let explicit_bin = manifest
            .get("bin")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_table)
            .find_map(|b| {
                let rel = str_of(b, "path").map(|p| normalize_rel(Path::new(p)))?;
                let full = member_root.join(&rel);
                full.is_file().then(|| {
                    let bname = str_of(b, "name").unwrap_or(&package_name).replace('-', "_");
                    (bname, full)
                })
            });
        let default_bin_path = member_root.join("src/main.rs");
        let (bin_crate_name, bin_root) = if let Some((bname, bpath)) = explicit_bin {
            (Some(bname), Some(bpath))
        } else if default_bin_path.is_file() {
            (Some(package_name.replace('-', "_")), Some(default_bin_path))
        } else {
            (None, None)
        };

        let dep_secs = dep_tables(&manifest, "dependencies");
        let dep_dirs = collect_workspace_dep_dirs(&dep_secs, ws_deps, &dir);
        scanned.push(ScannedCargoMember {
            dir,
            package_name,
            edition,
            lib_crate_name,
            lib_root,
            bin_crate_name,
            bin_root,
            dep_dirs,
        });
    }

    // Map workspace-relative member directory -> its lib crate name.
    let lib_by_dir: BTreeMap<&str, &str> = scanned
        .iter()
        .filter_map(|m| m.lib_crate_name.as_deref().map(|cname| (m.dir.as_str(), cname)))
        .collect();

    let mut specs = Vec::new();
    for m in &scanned {
        let mut resolved_deps: Vec<String> = m
            .dep_dirs
            .iter()
            .filter(|d| d.as_str() != m.dir.as_str())
            .filter_map(|d| lib_by_dir.get(d.as_str()).map(|s| (*s).to_string()))
            .collect();
        resolved_deps.sort();
        resolved_deps.dedup();

        if let (Some(lib_name), Some(lib_path)) = (&m.lib_crate_name, &m.lib_root) {
            specs.push(PipelinedCrateSpec {
                crate_name: lib_name.clone(),
                crate_type: "lib".to_string(),
                edition: m.edition.clone(),
                src_root: lib_path.clone(),
                deps: resolved_deps.clone(),
                extra_flags: Vec::new(),
            });
        }

        if let (Some(bin_name), Some(bin_path)) = (&m.bin_crate_name, &m.bin_root) {
            let effective_bin_name = if m.lib_crate_name.as_deref() == Some(bin_name.as_str()) {
                format!("{bin_name}_bin")
            } else {
                bin_name.clone()
            };
            let mut bin_deps = resolved_deps;
            if let Some(lib_name) = &m.lib_crate_name
                && !bin_deps.contains(lib_name)
            {
                bin_deps.push(lib_name.clone());
                bin_deps.sort();
            }
            let _ = &m.package_name;
            specs.push(PipelinedCrateSpec {
                crate_name: effective_bin_name,
                crate_type: "bin".to_string(),
                edition: m.edition.clone(),
                src_root: bin_path.clone(),
                deps: bin_deps,
                extra_flags: Vec::new(),
            });
        }
    }

    specs.sort_by(|a, b| a.crate_name.cmp(&b.crate_name));
    Ok(specs)
}

/// Result of a zero-`BUILD`-file Cargo workspace `.rmeta`-pipelined build.
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceBuildReport {
    pub workspace_root: PathBuf,
    pub crate_count: usize,
    pub plan: PipelinedBuildGraph,
    pub rmeta_report: RmetaEarlyCutoffReport,
    pub trace_path: Option<PathBuf>,
    pub critical_path_us: u64,
    pub elapsed_ms: u64,
}

fn build_cargo_workspace_pipelined_with_trace(
    workspace_root: &Path,
    out_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
    trace_out: Option<&Path>,
) -> Result<(WorkspaceBuildReport, CriticalPathReport), RunError> {
    let started = Instant::now();
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|e| internal(format!("canonicalize {}: {e}", workspace_root.display())))?;

    let lower_start = Instant::now();
    let specs = synthesize_cargo_workspace_pipelined_specs(&canonical_root)?;
    let lower_us = u64::try_from(lower_start.elapsed().as_micros()).unwrap_or(u64::MAX).max(1);

    let plan = plan_pipelined_rust_graph(&specs, out_dir)?;
    let rmeta_start_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let rmeta_report = execute_pipelined_rust_with_early_cutoff(&specs, out_dir, prev_rmeta_hashes)?;
    let rmeta_total_us = u64::try_from(started.elapsed().as_micros())
        .unwrap_or(u64::MAX)
        .saturating_sub(rmeta_start_us)
        .max(1);

    let mut recorder = BuildTraceRecorder::new();
    let lower_span_id = "workspace:lower".to_string();
    recorder.record(TraceSpan {
        id: lower_span_id.clone(),
        name: "cargo workspace lower".to_string(),
        category: TraceSpanCategory::Eval,
        worker_tid: 1,
        start_us: 0,
        duration_us: lower_us,
        cache_hit: false,
        deps: Vec::new(),
    });

    let compiled_set: BTreeSet<&str> = rmeta_report.compiled_crates.iter().map(String::as_str).collect();
    let per_compiled_us = if compiled_set.is_empty() {
        1
    } else {
        (rmeta_total_us / compiled_set.len() as u64).max(1)
    };

    let mut cursor_us = lower_us;
    for spec in &specs {
        let is_hit = !compiled_set.contains(spec.crate_name.as_str());
        let dur_us = if is_hit { 1 } else { per_compiled_us };
        let mut deps = vec![lower_span_id.clone()];
        deps.extend(spec.deps.iter().map(|d| format!("{d}:rmeta")));
        recorder.record(TraceSpan {
            id: format!("{}:rmeta", spec.crate_name),
            name: format!("rustc --emit=metadata {}", spec.crate_name),
            category: TraceSpanCategory::Rmeta,
            worker_tid: 2,
            start_us: cursor_us,
            duration_us: dur_us,
            cache_hit: is_hit,
            deps,
        });
        cursor_us = cursor_us.saturating_add(dur_us);
    }

    let cp_report = recorder.compute_critical_path();
    let trace_path = if let Some(path) = trace_out {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| internal(format!("create trace dir {}: {e}", parent.display())))?;
        }
        let chrome_json = recorder.to_chrome_trace_json();
        let bytes =
            serde_json::to_vec_pretty(&chrome_json).map_err(|e| internal(format!("encode chrome trace: {e}")))?;
        fs::write(path, bytes).map_err(|e| internal(format!("write trace {}: {e}", path.display())))?;
        Some(path.to_path_buf())
    } else {
        None
    };

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let report = WorkspaceBuildReport {
        workspace_root: canonical_root,
        crate_count: specs.len(),
        plan,
        rmeta_report,
        trace_path,
        critical_path_us: cp_report.critical_path_us,
        elapsed_ms,
    };
    Ok((report, cp_report))
}

/// Synthesizes `.rmeta`-pipelined specs directly from a Cargo workspace, executes
/// them with interface-hash early cutoff, records `TraceSpan`s into
/// [`BuildTraceRecorder`], and optionally writes Perfetto/Chrome `trace.json`.
pub fn build_cargo_workspace_pipelined(
    workspace_root: &Path,
    out_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
    trace_out: Option<&Path>,
) -> Result<WorkspaceBuildReport, RunError> {
    let (report, _cp) =
        build_cargo_workspace_pipelined_with_trace(workspace_root, out_dir, prev_rmeta_hashes, trace_out)?;
    Ok(report)
}

// ---------------------------------------------------------------------------
// Pillar #1b: Unified live `mantled` daemon (Unix-socket JSON-RPC)
// ---------------------------------------------------------------------------

/// Parsed host-wide compute-budget scheduler configuration loaded from
/// `MANTLE_GLOBAL_SCHEDULER_MAX_JOBS`, `MANTLE_GLOBAL_SCHEDULER_JOBSERVER_FIFO`, and
/// `MANTLE_CHUNK_AFFINITY_ENABLED`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulerEnvConfig {
    pub max_jobs: Option<usize>,
    pub jobserver_fifo_path: Option<PathBuf>,
    pub chunk_affinity_enabled: bool,
    pub chunk_affinity_explicit: bool,
}

impl Default for SchedulerEnvConfig {
    fn default() -> Self {
        Self {
            max_jobs: None,
            jobserver_fifo_path: None,
            chunk_affinity_enabled: true,
            chunk_affinity_explicit: false,
        }
    }
}

/// Validates a jobserver FIFO path against host security invariants:
/// - must be a non-empty, clean absolute path without whitespace, quotes, NUL, `.`, or `..`
/// - must never target `/run/secrets`
/// - must live under `/run/<dir>/<name>` (or under `std::env::temp_dir()` when `allow_temp_dir` is
///   enabled for tests)
pub fn validate_jobserver_fifo_path(raw: &str, allow_temp_dir: bool) -> Result<PathBuf, RunError> {
    if raw.is_empty()
        || raw.ends_with('/')
        || raw.contains('\0')
        || raw.contains('\'')
        || raw.contains('"')
        || raw.chars().any(char::is_whitespace)
    {
        return Err(internal(format!(
            "invalid {ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO} '{raw}': must be a clean absolute path without whitespace, quotes, NUL, or trailing '/'"
        )));
    }

    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(internal(format!(
            "invalid {ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO} '{raw}': must be an absolute path"
        )));
    }

    // Check raw slash-delimited segments because `Path::components()` silently strips
    // interior `.` and collapses `//`.
    if raw[1..].split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
        return Err(internal(format!(
            "invalid {ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO} '{raw}': path must not contain empty, '.', or '..' segments"
        )));
    }

    let mut normal_segments: Vec<&str> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(seg) => {
                let Some(seg_str) = seg.to_str() else {
                    return Err(internal(format!(
                        "invalid {ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO} '{raw}': non-UTF-8 path segment"
                    )));
                };
                if seg_str.is_empty() {
                    return Err(internal(format!(
                        "invalid {ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO} '{raw}': empty path segment"
                    )));
                }
                normal_segments.push(seg_str);
            }
            Component::ParentDir | Component::CurDir | Component::Prefix(_) => {
                return Err(internal(format!(
                    "invalid {ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO} '{raw}': path must not contain '.' or '..' traversal components"
                )));
            }
        }
    }

    if path.file_name().is_none() || normal_segments.len() < 2 {
        return Err(internal(format!(
            "invalid {ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO} '{raw}': must include a parent runtime directory and filename"
        )));
    }

    if path.starts_with("/run/secrets") {
        return Err(internal(format!(
            "invalid {ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO} '{raw}': /run/secrets is forbidden"
        )));
    }

    let under_run_subdir = normal_segments.first().copied() == Some("run") && normal_segments.len() >= 3;
    let under_temp_dir = allow_temp_dir && {
        let tmp = std::env::temp_dir();
        let canonical_tmp = fs::canonicalize(&tmp).unwrap_or_else(|_| tmp.clone());
        (path.starts_with(&tmp) && path != tmp) || (path.starts_with(&canonical_tmp) && path != canonical_tmp)
    };

    if !under_run_subdir && !under_temp_dir {
        return Err(internal(format!(
            "invalid {ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO} '{raw}': must be under /run/<dir>/<name>"
        )));
    }

    Ok(path.to_path_buf())
}

/// Pure, testable parser for host compute-budget scheduler environment variables.
pub fn parse_scheduler_env_from_lookup<F>(lookup: F, allow_temp_dir: bool) -> Result<SchedulerEnvConfig, RunError>
where F: Fn(&str) -> Option<String> {
    let max_jobs = match lookup(ENV_GLOBAL_SCHEDULER_MAX_JOBS) {
        Some(raw) => {
            let trimmed = raw.trim();
            let parsed = trimmed.parse::<usize>().map_err(|_| {
                internal(format!(
                    "invalid {ENV_GLOBAL_SCHEDULER_MAX_JOBS} '{raw}': expected positive integer in 1..={MAX_JOBSERVER_SLOTS}"
                ))
            })?;
            if parsed == 0 || parsed > MAX_JOBSERVER_SLOTS {
                return Err(internal(format!(
                    "invalid {ENV_GLOBAL_SCHEDULER_MAX_JOBS} '{raw}': expected positive integer in 1..={MAX_JOBSERVER_SLOTS}"
                )));
            }
            Some(parsed)
        }
        None => None,
    };

    let jobserver_fifo_path = match lookup(ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO) {
        Some(raw) => Some(validate_jobserver_fifo_path(&raw, allow_temp_dir)?),
        None => None,
    };

    let (chunk_affinity_enabled, chunk_affinity_explicit) = match lookup(ENV_CHUNK_AFFINITY_ENABLED) {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" => (true, true),
            "0" | "false" => (false, true),
            _ => {
                return Err(internal(format!(
                    "invalid {ENV_CHUNK_AFFINITY_ENABLED} '{raw}': expected one of '1', 'true', '0', 'false'"
                )));
            }
        },
        None => (true, false),
    };

    Ok(SchedulerEnvConfig {
        max_jobs,
        jobserver_fifo_path,
        chunk_affinity_enabled,
        chunk_affinity_explicit,
    })
}

/// Convenience helper parsing scheduler environment variables from a key-value map.
pub fn parse_scheduler_env_from_map(
    env: &BTreeMap<String, String>,
    allow_temp_dir: bool,
) -> Result<SchedulerEnvConfig, RunError> {
    parse_scheduler_env_from_lookup(|key| env.get(key).cloned(), allow_temp_dir)
}

impl SchedulerEnvConfig {
    /// Parses scheduler overrides from the current process environment.
    pub fn from_process_env() -> Result<Self, RunError> {
        parse_scheduler_env_from_lookup(|key| std::env::var(key).ok(), cfg!(test))
    }
}

/// Configuration for the always-on `mantled` daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MantledConfig {
    pub socket_path: PathBuf,
    pub store_prefix: String,
    pub sandbox_mode: String,
    pub network_mode: String,
    pub fleet_peers: Vec<String>,
    /// Optional path for persistent cross-restart DICE epoch and `.rmeta` hash snapshots.
    #[serde(default)]
    pub snapshot_path: Option<PathBuf>,
    /// Optional Unix socket file permissions mode (default: `0o600`; e.g. `0o660` for group
    /// access).
    #[serde(default)]
    pub socket_mode: Option<u32>,
    /// Optional explicit UID allowlist checked via `SO_PEERCRED` (default: owner UID + root `0`).
    #[serde(default)]
    pub allowed_uids: Option<Vec<u32>>,
    /// Optional daemon-wide concurrent build job cap for [`GlobalBuildScheduler`].
    #[serde(default)]
    pub max_jobs: Option<u32>,
    /// Optional daemon-wide CPU core budget for [`GlobalBuildScheduler`] and [`JobserverPool`].
    #[serde(default)]
    pub cores: Option<u32>,
    /// Optional daemon-wide concurrent substitution job cap for [`GlobalBuildScheduler`].
    #[serde(default)]
    pub max_substitution_jobs: Option<u32>,
    /// Optional daemon-wide reserved memory budget in bytes for [`GlobalBuildScheduler`].
    #[serde(default)]
    pub max_memory_bytes: Option<u64>,
    /// Whether to create a daemon-wide POSIX FIFO GNU Make / Cargo / Ninja jobserver pool
    /// (default: `true`).
    #[serde(default = "default_enable_jobserver")]
    pub enable_jobserver: bool,
    /// Optional explicit shared POSIX FIFO path (`0o660`) overriding the per-daemon FIFO path
    /// (populated from `MANTLE_GLOBAL_SCHEDULER_JOBSERVER_FIFO`).
    #[serde(default)]
    pub jobserver_fifo_path: Option<PathBuf>,
    /// Whether `chunk_affinity` remote builder placement is enabled (default: `true`;
    /// controlled via `MANTLE_CHUNK_AFFINITY_ENABLED`).
    #[serde(default = "default_chunk_affinity_enabled")]
    pub chunk_affinity_enabled: bool,
}

impl MantledConfig {
    /// Creates a `MantledConfig` with standard local defaults for `socket_path`.
    pub fn new(socket_path: PathBuf) -> Self {
        let snapshot_path = Some(
            socket_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .join("mantled-snapshot.json"),
        );
        Self {
            socket_path,
            store_prefix: "/nix/store".to_string(),
            sandbox_mode: "local".to_string(),
            network_mode: "restricted".to_string(),
            fleet_peers: Vec::new(),
            snapshot_path,
            socket_mode: None,
            allowed_uids: None,
            max_jobs: None,
            cores: None,
            max_substitution_jobs: None,
            max_memory_bytes: None,
            enable_jobserver: true,
            jobserver_fifo_path: None,
            chunk_affinity_enabled: true,
        }
    }

    /// Applies parsed [`SchedulerEnvConfig`] overrides without clobbering explicit config fields.
    pub fn apply_scheduler_env(&mut self, env_cfg: &SchedulerEnvConfig) {
        if self.max_jobs.is_none()
            && let Some(max_jobs) = env_cfg.max_jobs
            && let Ok(max_jobs_u32) = u32::try_from(max_jobs)
        {
            self.max_jobs = Some(max_jobs_u32);
        }
        if self.jobserver_fifo_path.is_none()
            && let Some(fifo_path) = &env_cfg.jobserver_fifo_path
        {
            self.jobserver_fifo_path = Some(fifo_path.clone());
        }
        if env_cfg.chunk_affinity_explicit {
            self.chunk_affinity_enabled = env_cfg.chunk_affinity_enabled;
        }
    }

    /// Resolves effective daemon-wide [`GlobalSchedulerLimits`] from explicit config overrides
    /// or detected host parallelism.
    pub fn resolve_scheduler_limits(&self) -> GlobalSchedulerLimits {
        let detected_cores = std::thread::available_parallelism()
            .map(|n| u32::try_from(n.get()).unwrap_or(u32::MAX))
            .unwrap_or(4)
            .max(1);
        let max_cores = self.cores.unwrap_or_else(|| self.max_jobs.unwrap_or(detected_cores)).max(1);
        let max_jobs = self.max_jobs.unwrap_or(max_cores).max(1);
        let max_substitution_jobs =
            self.max_substitution_jobs.unwrap_or_else(|| max_jobs.saturating_mul(2).max(4)).max(1);
        let max_memory_bytes = self.max_memory_bytes.unwrap_or(DEFAULT_SCHEDULER_MAX_MEMORY_BYTES);
        GlobalSchedulerLimits {
            max_jobs,
            max_cores,
            max_substitution_jobs,
            max_memory_bytes,
        }
    }

    fn runtime_state_dir(&self) -> PathBuf {
        self.snapshot_path
            .as_deref()
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| self.socket_path.parent().filter(|p| !p.as_os_str().is_empty()))
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    }
}

/// Injects `MAKEFLAGS` and `CARGO_MAKEFLAGS` into `env` when a daemon-wide [`JobserverPool`]
/// is active so concurrent child Make / Cargo / Ninja builds share one unified token pool.
pub fn inject_jobserver_env(env: &mut BTreeMap<String, String>, jobserver: Option<&JobserverPool>) {
    let Some(pool) = jobserver else {
        return;
    };
    inject_jobserver_makeflags(env, &pool.makeflags_value());
}

/// Injects a formatted `--jobserver-auth=fifo:<path>` token into `MAKEFLAGS` and
/// `CARGO_MAKEFLAGS` in `env`, preserving any existing non-jobserver flags.
pub fn inject_jobserver_makeflags(env: &mut BTreeMap<String, String>, makeflags: &str) {
    let trimmed = makeflags.trim();
    if trimmed.is_empty() {
        return;
    }
    let merged = match env.get("MAKEFLAGS").map(|value| value.trim()) {
        Some(existing) if !existing.is_empty() => {
            if existing.contains("--jobserver-auth=") {
                existing.to_string()
            } else {
                format!("{existing} {trimmed}")
            }
        }
        _ => trimmed.to_string(),
    };
    env.insert("MAKEFLAGS".to_string(), merged.clone());
    env.insert("CARGO_MAKEFLAGS".to_string(), merged);
}

/// Persistent cross-restart snapshot of `mantled` DICE epoch and `.rmeta` hashes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MantledSnapshot {
    pub version: u32,
    pub dice_epoch: u64,
    pub prev_rmeta_hashes: BTreeMap<PathBuf, BTreeMap<String, String>>,
}

/// Serializable/deserializable mirror of [`CriticalPathReport`] for RPC responses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MantledCriticalPathReport {
    pub total_wall_us: u64,
    pub total_work_us: u64,
    pub critical_path_us: u64,
    pub parallelism_factor: f64,
    pub critical_path_span_ids: Vec<String>,
    pub cache_hit_count: usize,
    pub total_spans: usize,
}

impl From<CriticalPathReport> for MantledCriticalPathReport {
    fn from(r: CriticalPathReport) -> Self {
        Self {
            total_wall_us: r.total_wall_us,
            total_work_us: r.total_work_us,
            critical_path_us: r.critical_path_us,
            parallelism_factor: r.parallelism_factor,
            critical_path_span_ids: r.critical_path_span_ids,
            cache_hit_count: r.cache_hit_count,
            total_spans: r.total_spans,
        }
    }
}

/// Newline-delimited JSON-RPC request accepted by `mantled`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MantledRequest {
    Ping,
    Status,
    WatchDir {
        path: PathBuf,
    },
    Query {
        workspace: PathBuf,
        expr: String,
    },
    BuildWorkspace {
        workspace: PathBuf,
        out_dir: PathBuf,
        trace_out: Option<PathBuf>,
        #[serde(default)]
        full_link: bool,
        #[serde(default)]
        stamp_provenance: bool,
    },
    BuildCppAbi {
        manifest: PathBuf,
        out_dir: PathBuf,
    },
    BuildCargoFull {
        workspace: PathBuf,
        out_dir: PathBuf,
    },
    LastTrace,
    Shutdown,
}

/// Newline-delimited JSON-RPC response returned by `mantled`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MantledResponse {
    Pong {
        version: String,
        pid: u32,
        dice_epoch: u64,
        watched_dirs: Vec<PathBuf>,
        fleet_peers: Vec<String>,
        sandbox_hash: String,
        #[serde(default)]
        signing_pubkey_hex: String,
    },
    Status {
        version: String,
        pid: u32,
        dice_epoch: u64,
        watched_dirs: Vec<PathBuf>,
        fleet_peers: Vec<String>,
        sandbox_hash: String,
        #[serde(default)]
        signing_pubkey_hex: String,
        scheduler_limits: GlobalSchedulerLimits,
        scheduler_snapshot: GlobalSchedulerSnapshot,
        #[serde(default)]
        jobserver_makeflags: Option<String>,
        #[serde(default)]
        jobserver_fifo_path: Option<PathBuf>,
        #[serde(default = "default_chunk_affinity_enabled")]
        chunk_affinity_enabled: bool,
    },
    Watched {
        path: PathBuf,
        watched_dirs: usize,
    },
    QueryResult {
        targets: Vec<String>,
        path_order: Option<Vec<String>>,
    },
    BuildWorkspace {
        workspace_root: PathBuf,
        crate_count: usize,
        compiled_rmeta: usize,
        #[serde(default)]
        compiled_rlibs: usize,
        #[serde(default)]
        linked_bins: usize,
        skipped_downstream_via_early_cutoff: usize,
        skipped_unchanged: usize,
        compiled_crates: Vec<String>,
        rmeta_hashes: BTreeMap<String, String>,
        #[serde(default)]
        binary_outputs: BTreeMap<String, PathBuf>,
        #[serde(default)]
        stamped_binaries: Vec<PathBuf>,
        trace_path: Option<PathBuf>,
        critical_path_us: u64,
        elapsed_ms: u64,
        dice_epoch: u64,
        report: serde_json::Value,
    },
    BuildCppAbiResult {
        compiled_libs: usize,
        linked_bins: usize,
        skipped_downstream_via_abi_cutoff: usize,
        skipped_unchanged: usize,
        compiled_targets: Vec<String>,
        binary_outputs: BTreeMap<String, PathBuf>,
        elapsed_ms: u64,
    },
    BuildCargoFullResult {
        executed_build_scripts: usize,
        compiled_proc_macros: usize,
        compiled_external_crates: usize,
        compiled_workspace_libs: usize,
        linked_bins: usize,
        cas_hits: usize,
        binary_outputs: BTreeMap<String, PathBuf>,
        elapsed_ms: u64,
    },
    LastTrace {
        report: Option<MantledCriticalPathReport>,
    },
    ShutdownAck,
    Error {
        message: String,
    },
}

#[derive(Debug, Clone)]
struct CachedWorkspaceResult {
    dice_epoch: u64,
    response: MantledResponse,
    expected_binary_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
struct CachedCppAbiResult {
    dice_epoch: u64,
    total_targets: usize,
    binary_outputs: BTreeMap<String, PathBuf>,
    expected_binary_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
struct CachedCargoFullResult {
    dice_epoch: u64,
    total_actions: usize,
    binary_outputs: BTreeMap<String, PathBuf>,
    expected_binary_paths: Vec<PathBuf>,
}

type CleanBuildCacheKey = (PathBuf, PathBuf, bool, bool);
type PathPairKey = (PathBuf, PathBuf);

fn insert_bounded<K: Ord, V>(map: &mut BTreeMap<K, V>, key: K, value: V, max_entries: usize) {
    if map.len() >= max_entries && !map.contains_key(&key) {
        let _ = map.pop_first();
    }
    map.insert(key, value);
}

fn compact_workspace_response_for_cache(response: &MantledResponse) -> MantledResponse {
    let mut compact = response.clone();
    if let MantledResponse::BuildWorkspace {
        compiled_crates,
        report,
        ..
    } = &mut compact
    {
        compiled_crates.clear();
        compiled_crates.shrink_to_fit();
        // Drop the full serialized report JSON tree from long-lived daemon RAM.
        *report = serde_json::Value::Null;
    }
    compact
}

struct MantledState {
    config: MantledConfig,
    sandbox_hash: String,
    signing_key: SigningKey,
    signing_pubkey_hex: String,
    base_dice_epoch: u64,
    dice: DiceEngine,
    watcher: InotifyDiceWatcher,
    /// Persistent per-workspace `.rmeta` interface hashes held in daemon RAM.
    prev_rmeta_hashes: BTreeMap<PathBuf, BTreeMap<String, String>>,
    /// Canonical workspace roots currently covered by recursive `inotify` watches.
    auto_watched_workspaces: BTreeSet<PathBuf>,
    /// Epoch-validated clean build responses for `<0.5 ms` no-op RPC fast path.
    last_clean_builds: BTreeMap<CleanBuildCacheKey, CachedWorkspaceResult>,
    /// Epoch-validated clean C/C++ ABI pipeline results for `<0.1 ms` no-op RPC fast path.
    last_clean_cpp_builds: BTreeMap<PathPairKey, CachedCppAbiResult>,
    /// Epoch-validated clean full Cargo workspace results for `<0.1 ms` no-op RPC fast path.
    last_clean_cargo_full_builds: BTreeMap<PathPairKey, CachedCargoFullResult>,
    /// Per-output-directory build mutexes so concurrent builds targeting the same
    /// `out_dir` serialize cleanly without clobbering intermediate artifacts, while
    /// distinct `out_dir`s continue building in parallel.
    out_dir_locks: BTreeMap<PathBuf, Arc<Mutex<()>>>,
    last_trace: Option<MantledCriticalPathReport>,
    /// Single daemon-wide resource admission scheduler preventing host oversubscription across
    /// concurrent client sessions.
    global_scheduler: Arc<GlobalBuildScheduler>,
    /// Optional daemon-wide `0o600` POSIX FIFO jobserver pool shared by concurrent builds.
    jobserver: Option<Arc<JobserverPool>>,
}

fn normalize_out_dir_key(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map(|cwd| cwd.join(path)).unwrap_or_else(|_| path.to_path_buf())
    };
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while let Some(parent) = cur.parent() {
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut out = canon_parent;
            if let Some(name) = cur.file_name() {
                out.push(name);
            }
            for seg in tail.into_iter().rev() {
                out.push(seg);
            }
            return out;
        }
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        cur = parent;
    }
    abs
}

impl MantledState {
    fn effective_dice_epoch(&self) -> u64 {
        self.base_dice_epoch.saturating_add(self.dice.epoch())
    }

    fn scheduler_snapshot(&self) -> GlobalSchedulerSnapshot {
        self.global_scheduler.snapshot()
    }

    fn jobserver_makeflags(&self) -> Option<String> {
        self.jobserver.as_deref().map(JobserverPool::makeflags_value)
    }

    fn build_environment_map(&self) -> BTreeMap<String, String> {
        build_scheduler_environment_map(
            &self.global_scheduler.limits(),
            self.jobserver.as_deref(),
            self.config.chunk_affinity_enabled,
        )
    }

    fn persist_snapshot(&self) {
        let Some(path) = &self.config.snapshot_path else {
            return;
        };
        let snapshot = MantledSnapshot {
            version: MANTLED_SNAPSHOT_VERSION,
            dice_epoch: self.effective_dice_epoch(),
            prev_rmeta_hashes: self.prev_rmeta_hashes.clone(),
        };
        let _ = save_snapshot_atomic(path, &snapshot);
    }
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| internal(format!("create dir {}: {e}", parent.display())))?;
    }
    let seq = SNAPSHOT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| internal(format!("write {}: {e}", tmp.display())))?;
    fs::rename(&tmp, path).map_err(|e| internal(format!("rename {} -> {}: {e}", tmp.display(), path.display())))
}

fn load_snapshot(path: &Path) -> Result<Option<MantledSnapshot>, RunError> {
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(path).map_err(|e| internal(format!("read snapshot {}: {e}", path.display())))?;
    let snapshot: MantledSnapshot =
        serde_json::from_slice(&bytes).map_err(|e| internal(format!("decode snapshot {}: {e}", path.display())))?;
    Ok(Some(snapshot))
}

fn save_snapshot_atomic(path: &Path, snapshot: &MantledSnapshot) -> Result<(), RunError> {
    let bytes = serde_json::to_vec_pretty(snapshot).map_err(|e| internal(format!("encode snapshot: {e}")))?;
    write_file_atomic(path, &bytes)
}

fn signing_key_path_for(config: &MantledConfig) -> PathBuf {
    if let Some(snap) = &config.snapshot_path {
        snap.with_extension("ed25519.key")
    } else {
        config.socket_path.with_extension("ed25519.key")
    }
}

fn load_or_create_signing_key(path: &Path) -> Result<SigningKey, RunError> {
    if path.is_file() {
        let raw = fs::read(path).map_err(|e| internal(format!("read signing key {}: {e}", path.display())))?;
        if raw.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&raw);
            return Ok(SigningKey::from_bytes(&arr));
        }
        let text = std::str::from_utf8(&raw)
            .map_err(|e| internal(format!("invalid utf8 signing key {}: {e}", path.display())))?
            .trim();
        let decoded = HEXLOWER
            .decode(text.as_bytes())
            .map_err(|e| internal(format!("invalid hex signing key {}: {e}", path.display())))?;
        if decoded.len() != 32 {
            return Err(internal(format!(
                "invalid signing key length {} in {} (expected 32 bytes)",
                decoded.len(),
                path.display()
            )));
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&decoded);
        return Ok(SigningKey::from_bytes(&arr));
    }

    let mut secret = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut secret);
    let key = SigningKey::from_bytes(&secret);
    let hex = HEXLOWER.encode(&secret);
    write_file_atomic(path, hex.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

fn is_elf64_file(path: &Path) -> bool {
    use std::io::Read as _;
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 5];
    file.read_exact(&mut magic).is_ok() && magic[0..4] == *b"\x7fELF" && magic[4] == 2
}

struct FullWorkspaceBuildOutcome {
    workspace_root: PathBuf,
    crate_count: usize,
    full_report: FullPipelinedBuildReport,
    stamped_binaries: Vec<PathBuf>,
    trace_path: Option<PathBuf>,
    cp_report: CriticalPathReport,
    elapsed_ms: u64,
}

fn build_cargo_workspace_full_pipelined_with_trace(
    workspace_root: &Path,
    out_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
    trace_out: Option<&Path>,
    stamp_provenance: bool,
    sandbox_hash: &str,
    signing_key: &SigningKey,
    signing_pubkey_hex: &str,
) -> Result<FullWorkspaceBuildOutcome, RunError> {
    let started = Instant::now();
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|e| internal(format!("canonicalize {}: {e}", workspace_root.display())))?;

    let lower_start = Instant::now();
    let specs = synthesize_cargo_workspace_pipelined_specs(&canonical_root)?;
    let lower_us = u64::try_from(lower_start.elapsed().as_micros()).unwrap_or(u64::MAX).max(1);

    let _plan = plan_pipelined_rust_graph(&specs, out_dir)?;
    let exec_start_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let full_report = execute_full_pipelined_rust_build(&specs, out_dir, prev_rmeta_hashes)?;
    let exec_total_us = u64::try_from(started.elapsed().as_micros())
        .unwrap_or(u64::MAX)
        .saturating_sub(exec_start_us)
        .max(1);

    let mut stamped_binaries = Vec::new();
    if stamp_provenance {
        let built_at_unix_s = resolve_deterministic_built_at_unix_s();
        for (bin_name, bin_path) in &full_report.binary_outputs {
            if !is_elf64_file(bin_path) {
                continue;
            }
            let elf_load_segments_blake3 = compute_elf_load_segments_blake3(bin_path)?;
            let mut src_hasher = blake3::Hasher::new();
            src_hasher.update(b"mantle.workspace-source.v1\0");
            src_hasher.update(bin_name.as_bytes());
            for (crate_name, rmeta_hash) in &full_report.rmeta_hashes {
                src_hasher.update(crate_name.as_bytes());
                src_hasher.update(b"=");
                src_hasher.update(rmeta_hash.as_bytes());
                src_hasher.update(b"\n");
            }
            let source_blake3 = format!("blake3:{}", src_hasher.finalize().to_hex());

            let mut act_hasher = blake3::Hasher::new();
            act_hasher.update(b"mantle.full-link-action.v1\0");
            act_hasher.update(sandbox_hash.as_bytes());
            act_hasher.update(b"\0");
            act_hasher.update(bin_name.as_bytes());
            act_hasher.update(b"\0");
            act_hasher.update(source_blake3.as_bytes());
            let action_digest = format!("blake3:{}", act_hasher.finalize().to_hex());

            let claims = MantleProvenanceClaims {
                schema: SLSA_PROVENANCE_SCHEMA_V2.to_string(),
                action_digest,
                sandbox_profile_hash: sandbox_hash.to_string(),
                source_blake3,
                output_name: bin_name.clone(),
                builder_endpoint_id: format!("mantled:{signing_pubkey_hex}"),
                built_at_unix_s,
                elf_load_segments_blake3,
            };
            let signed = sign_provenance_claims(&claims, &[("mantled", signing_key)])?;
            stamp_signed_provenance_on_elf(bin_path, &signed)?;
            refresh_pipelined_binary_sidecar(out_dir, bin_name)?;
            stamped_binaries.push(bin_path.clone());
        }
    }

    let mut recorder = BuildTraceRecorder::new();
    let lower_span_id = "workspace:lower".to_string();
    recorder.record(TraceSpan {
        id: lower_span_id.clone(),
        name: "cargo workspace lower".to_string(),
        category: TraceSpanCategory::Eval,
        worker_tid: 1,
        start_us: 0,
        duration_us: lower_us,
        cache_hit: false,
        deps: Vec::new(),
    });

    let active_units = (full_report.compiled_rmeta + full_report.compiled_rlibs + full_report.linked_bins).max(1);
    let per_unit_us = (exec_total_us / active_units as u64).max(1);
    let mut cursor_us = lower_us;
    for spec in &specs {
        if spec.crate_type == "lib" {
            let mut rmeta_deps = vec![lower_span_id.clone()];
            rmeta_deps.extend(spec.deps.iter().map(|d| format!("{d}:rmeta")));
            let rmeta_hit = full_report.compiled_rmeta == 0;
            let rmeta_dur = if rmeta_hit { 1 } else { per_unit_us };
            recorder.record(TraceSpan {
                id: format!("{}:rmeta", spec.crate_name),
                name: format!("rustc --emit=metadata {}", spec.crate_name),
                category: TraceSpanCategory::Rmeta,
                worker_tid: 2,
                start_us: cursor_us,
                duration_us: rmeta_dur,
                cache_hit: rmeta_hit,
                deps: rmeta_deps,
            });
            cursor_us = cursor_us.saturating_add(rmeta_dur);

            let rlib_hit = full_report.compiled_rlibs == 0;
            let rlib_dur = if rlib_hit { 1 } else { per_unit_us };
            recorder.record(TraceSpan {
                id: format!("{}:rlib", spec.crate_name),
                name: format!("rustc --emit=link (rlib) {}", spec.crate_name),
                category: TraceSpanCategory::Codegen,
                worker_tid: 3,
                start_us: cursor_us,
                duration_us: rlib_dur,
                cache_hit: rlib_hit,
                deps: vec![format!("{}:rmeta", spec.crate_name)],
            });
            cursor_us = cursor_us.saturating_add(rlib_dur);
        } else {
            let bin_hit = full_report.linked_bins == 0;
            let bin_dur = if bin_hit { 1 } else { per_unit_us };
            let mut bin_deps = vec![lower_span_id.clone()];
            bin_deps.extend(spec.deps.iter().map(|d| format!("{d}:rlib")));
            recorder.record(TraceSpan {
                id: format!("{}:bin", spec.crate_name),
                name: format!("rustc --emit=link (bin) {}", spec.crate_name),
                category: TraceSpanCategory::Link,
                worker_tid: 4,
                start_us: cursor_us,
                duration_us: bin_dur,
                cache_hit: bin_hit,
                deps: bin_deps,
            });
            cursor_us = cursor_us.saturating_add(bin_dur);
        }
    }

    let cp_report = recorder.compute_critical_path();
    let trace_path = if let Some(path) = trace_out {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| internal(format!("create trace dir {}: {e}", parent.display())))?;
        }
        let chrome_json = recorder.to_chrome_trace_json();
        let bytes =
            serde_json::to_vec_pretty(&chrome_json).map_err(|e| internal(format!("encode chrome trace: {e}")))?;
        fs::write(path, bytes).map_err(|e| internal(format!("write trace {}: {e}", path.display())))?;
        Some(path.to_path_buf())
    } else {
        None
    };

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(FullWorkspaceBuildOutcome {
        workspace_root: canonical_root,
        crate_count: specs.len(),
        full_report,
        stamped_binaries,
        trace_path,
        cp_report,
        elapsed_ms,
    })
}

fn build_scheduler_environment_map(
    limits: &GlobalSchedulerLimits,
    jobserver: Option<&JobserverPool>,
    chunk_affinity_enabled: bool,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    inject_jobserver_env(&mut env, jobserver);
    env.insert(ENV_GLOBAL_SCHEDULER_MAX_JOBS.to_string(), limits.max_jobs.to_string());
    if let Some(pool) = jobserver {
        env.insert(ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO.to_string(), pool.fifo_path().display().to_string());
    }
    env.insert(ENV_CHUNK_AFFINITY_ENABLED.to_string(), if chunk_affinity_enabled { "1" } else { "0" }.to_string());
    env
}

/// Handle to a running live `mantled` daemon instance.
pub struct MantledServerHandle {
    socket_path: PathBuf,
    global_scheduler: Arc<GlobalBuildScheduler>,
    jobserver: Option<Arc<JobserverPool>>,
    chunk_affinity_enabled: bool,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
}

impl MantledServerHandle {
    /// Path to the Unix domain socket served by this daemon.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns the daemon-wide [`GlobalBuildScheduler`] shared across all client sessions.
    pub fn scheduler(&self) -> Arc<GlobalBuildScheduler> {
        Arc::clone(&self.global_scheduler)
    }

    /// Returns a consistent point-in-time [`GlobalSchedulerSnapshot`] for daemon status/health.
    pub fn scheduler_snapshot(&self) -> GlobalSchedulerSnapshot {
        self.global_scheduler.snapshot()
    }

    /// Returns the optional daemon-wide [`JobserverPool`], if active.
    pub fn jobserver(&self) -> Option<Arc<JobserverPool>> {
        self.jobserver.as_ref().map(Arc::clone)
    }

    /// Returns `--jobserver-auth=fifo:<path>` when the daemon-wide jobserver pool is active.
    pub fn jobserver_makeflags(&self) -> Option<String> {
        self.jobserver.as_deref().map(JobserverPool::makeflags_value)
    }

    /// Returns whether `chunk_affinity` remote placement is enabled on this daemon.
    pub fn chunk_affinity_enabled(&self) -> bool {
        self.chunk_affinity_enabled
    }

    /// Scores remote builder placement via `chunk_affinity` when enabled, or returns `Ok(None)`
    /// when `MANTLE_CHUNK_AFFINITY_ENABLED` disabled chunk-affinity placement.
    pub fn score_remote_placement(
        &self,
        demand: &BuildPlacementDemand,
        builders: &[RemoteBuilderProfile],
    ) -> Result<Option<PlacementDecision>, PlacementError> {
        if !self.chunk_affinity_enabled {
            return Ok(None);
        }
        score_builder_placement(demand, builders).map(Some)
    }

    /// Constructs a build environment map with `MAKEFLAGS`, `CARGO_MAKEFLAGS`, and host
    /// compute-budget scheduler variables injected for child builds.
    pub fn build_environment_map(&self) -> BTreeMap<String, String> {
        build_scheduler_environment_map(
            &self.global_scheduler.limits(),
            self.jobserver.as_deref(),
            self.chunk_affinity_enabled,
        )
    }

    /// Gracefully stops the daemon listener and removes its Unix socket file.
    pub async fn shutdown(mut self) -> Result<(), RunError> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join_handle.take() {
            handle.await.map_err(|e| internal(format!("mantled task join failed: {e}")))?;
        }
        let _ = self.jobserver.take();
        let _ = fs::remove_file(&self.socket_path);
        Ok(())
    }

    /// Waits until either the daemon exits on its own (for example via a
    /// `Shutdown` RPC from `mantle daemon stop`) or `signal` completes, then
    /// gracefully shuts down the daemon and removes its Unix socket file.
    pub async fn wait_or_shutdown<F>(mut self, signal: F) -> Result<(), RunError>
    where F: std::future::Future<Output = ()> {
        if let Some(mut handle) = self.join_handle.take() {
            tokio::select! {
                res = &mut handle => {
                    res.map_err(|e| internal(format!("mantled task join failed: {e}")))?;
                }
                _ = signal => {
                    if let Some(tx) = self.shutdown_tx.take() {
                        let _ = tx.send(());
                    }
                    handle
                        .await
                        .map_err(|e| internal(format!("mantled task join failed: {e}")))?;
                }
            }
        }
        let _ = self.jobserver.take();
        let _ = fs::remove_file(&self.socket_path);
        Ok(())
    }
}

impl Drop for MantledServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join_handle.take() {
            handle.abort();
        }
        let _ = self.jobserver.take();
        let _ = fs::remove_file(&self.socket_path);
    }
}

/// Starts the live `mantled` daemon listening on `config.socket_path`.
pub async fn start_mantled_daemon(mut config: MantledConfig) -> Result<MantledServerHandle, RunError> {
    let env_cfg = SchedulerEnvConfig::from_process_env()?;
    config.apply_scheduler_env(&env_cfg);

    let validated_fifo_path = match &config.jobserver_fifo_path {
        Some(path) => {
            let raw = path.to_str().ok_or_else(|| {
                internal(format!(
                    "invalid {ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO}: path '{}' is not valid UTF-8",
                    path.display()
                ))
            })?;
            Some(validate_jobserver_fifo_path(raw, cfg!(test))?)
        }
        None => None,
    };

    if let Some(parent) = config.socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| internal(format!("create socket parent {}: {e}", parent.display())))?;
    }
    if config.socket_path.exists() {
        let _ = fs::remove_file(&config.socket_path);
    }

    let listener = UnixListener::bind(&config.socket_path)
        .map_err(|e| internal(format!("bind unix socket {}: {e}", config.socket_path.display())))?;
    #[cfg(unix)]
    {
        let mode = config.socket_mode.unwrap_or(DEFAULT_SOCKET_MODE);
        fs::set_permissions(&config.socket_path, fs::Permissions::from_mode(mode))
            .map_err(|e| internal(format!("chmod unix socket {} to {:o}: {e}", config.socket_path.display(), mode)))?;
    }
    let allowed_uids: Arc<BTreeSet<u32>> = Arc::new(resolve_mantled_allowed_uids(config.allowed_uids.as_deref()));
    let conn_semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_RPC_CONNECTIONS));

    let profile = detect_current_sandbox_profile(&config.store_prefix, &config.sandbox_mode, &config.network_mode, &[]);
    let sandbox_hash = compute_sandbox_profile_hash(&profile);
    let key_path = signing_key_path_for(&config);
    let signing_key = load_or_create_signing_key(&key_path)?;
    let signing_pubkey_hex = HEXLOWER.encode(signing_key.verifying_key().as_bytes());

    let (base_dice_epoch, prev_rmeta_hashes) = match &config.snapshot_path {
        Some(snap_path) => match load_snapshot(snap_path)? {
            Some(snap) => (snap.dice_epoch, snap.prev_rmeta_hashes),
            None => (0, BTreeMap::new()),
        },
        None => (0, BTreeMap::new()),
    };

    let watcher = InotifyDiceWatcher::new()?;
    let socket_path = config.socket_path.clone();

    let scheduler_limits = config.resolve_scheduler_limits();
    let global_scheduler = Arc::new(GlobalBuildScheduler::new(scheduler_limits));
    let jobserver = if config.enable_jobserver {
        let total_slots = usize::try_from(scheduler_limits.max_cores).unwrap_or(1).clamp(1, MAX_JOBSERVER_SLOTS);
        let pool_result = if let Some(fifo_path) = &validated_fifo_path {
            JobserverPool::create_at_path(
                fifo_path,
                total_slots,
                JobserverMode::ImplicitFirstToken,
                SHARED_GROUP_FIFO_PERMISSIONS,
            )
        } else {
            let runtime_dir = config.runtime_state_dir();
            fs::create_dir_all(&runtime_dir)
                .map_err(|e| internal(format!("create jobserver runtime dir {}: {e}", runtime_dir.display())))?;
            JobserverPool::create(&runtime_dir, total_slots)
        };
        match pool_result {
            Ok(pool) => Some(Arc::new(pool)),
            Err(JobserverError::UnsupportedPlatform) => None,
            Err(err) => return Err(internal(format!("create daemon jobserver pool: {err}"))),
        }
    } else {
        None
    };

    let chunk_affinity_enabled = config.chunk_affinity_enabled;
    let state = Arc::new(Mutex::new(MantledState {
        config,
        sandbox_hash,
        signing_key,
        signing_pubkey_hex,
        base_dice_epoch,
        dice: DiceEngine::new(),
        watcher,
        prev_rmeta_hashes,
        auto_watched_workspaces: BTreeSet::new(),
        last_clean_builds: BTreeMap::new(),
        last_clean_cpp_builds: BTreeMap::new(),
        last_clean_cargo_full_builds: BTreeMap::new(),
        out_dir_locks: BTreeMap::new(),
        last_trace: None,
        global_scheduler: Arc::clone(&global_scheduler),
        jobserver: jobserver.clone(),
    }));

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let (rpc_shutdown_tx, mut rpc_shutdown_rx) = oneshot::channel::<()>();
    let rpc_shutdown_cell = Arc::new(Mutex::new(Some(rpc_shutdown_tx)));

    let task_socket = socket_path.clone();
    let task_state = Arc::clone(&state);
    let join_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                _ = &mut rpc_shutdown_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _addr)) = accepted else {
                        break;
                    };
                    if !peer_cred_uid_allowed(&stream, &allowed_uids) {
                        drop(stream);
                        continue;
                    }
                    let Ok(permit) = Arc::clone(&conn_semaphore).try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let state_cloned = Arc::clone(&task_state);
                    let shutdown_cell = Arc::clone(&rpc_shutdown_cell);
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _ = handle_connection(stream, state_cloned, shutdown_cell).await;
                    });
                }
            }
        }
        {
            let guard = task_state.lock().await;
            guard.persist_snapshot();
        }
        drop(listener);
        let _ = fs::remove_file(&task_socket);
    });

    Ok(MantledServerHandle {
        socket_path,
        global_scheduler,
        jobserver,
        chunk_affinity_enabled,
        shutdown_tx: Some(shutdown_tx),
        join_handle: Some(join_handle),
    })
}

fn resolve_mantled_allowed_uids(configured: Option<&[u32]>) -> BTreeSet<u32> {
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

fn peer_cred_uid_allowed(stream: &UnixStream, allowed_uids: &BTreeSet<u32>) -> bool {
    match stream.peer_cred() {
        Ok(cred) => allowed_uids.contains(&cred.uid()),
        Err(_) => false,
    }
}

async fn handle_connection(
    stream: UnixStream,
    state: Arc<Mutex<MantledState>>,
    shutdown_cell: Arc<Mutex<Option<oneshot::Sender<()>>>>,
) -> Result<(), RunError> {
    let (reader, mut writer) = stream.into_split();
    let bounded_reader = reader.take((MAX_RPC_LINE_BYTES as u64).saturating_add(1));
    let mut lines = BufReader::with_capacity(RPC_BUF_READER_CAPACITY, bounded_reader);
    let mut raw_line = Vec::new();
    let n = match tokio::time::timeout(RPC_LINE_READ_TIMEOUT, lines.read_until(b'\n', &mut raw_line)).await {
        Ok(Ok(n)) => n,
        Ok(Err(e)) => return Err(internal(format!("read rpc request: {e}"))),
        Err(_) => {
            let err_resp = MantledResponse::Error {
                message: "rpc request read timed out".to_string(),
            };
            let _ = write_response(&mut writer, &err_resp).await;
            return Ok(());
        }
    };
    if n == 0 {
        return Ok(());
    }
    if raw_line.len() > MAX_RPC_LINE_BYTES {
        let err_resp = MantledResponse::Error {
            message: format!("rpc request line exceeds maximum limit of {MAX_RPC_LINE_BYTES} bytes"),
        };
        let _ = write_response(&mut writer, &err_resp).await;
        return Ok(());
    }
    let line = match String::from_utf8(raw_line) {
        Ok(s) => s,
        Err(e) => {
            let err_resp = MantledResponse::Error {
                message: format!("invalid utf-8 rpc request: {e}"),
            };
            write_response(&mut writer, &err_resp).await?;
            return Ok(());
        }
    };

    let request: MantledRequest = match serde_json::from_str(line.trim()) {
        Ok(req) => req,
        Err(e) => {
            let err_resp = MantledResponse::Error {
                message: format!("invalid request json: {e}"),
            };
            write_response(&mut writer, &err_resp).await?;
            return Ok(());
        }
    };

    let is_shutdown = matches!(request, MantledRequest::Shutdown);
    let response = dispatch_request(request, state).await;
    write_response(&mut writer, &response).await?;

    if is_shutdown && let Some(tx) = shutdown_cell.lock().await.take() {
        let _ = tx.send(());
    }
    Ok(())
}

async fn write_response(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    response: &MantledResponse,
) -> Result<(), RunError> {
    let mut payload = serde_json::to_vec(response).map_err(|e| internal(format!("encode rpc response: {e}")))?;
    payload.push(b'\n');
    writer.write_all(&payload).await.map_err(|e| internal(format!("write rpc response: {e}")))?;
    writer.flush().await.map_err(|e| internal(format!("flush rpc response: {e}")))?;
    Ok(())
}

async fn acquire_daemon_build_lease(
    scheduler: &GlobalBuildScheduler,
    client_id: String,
    requested_cores: u32,
) -> Result<ScheduledSlotLease, MantledResponse> {
    scheduler
        .acquire(GlobalAdmissionRequest {
            client_id,
            priority_class: OperatorPolicyClass::Ordinary,
            requested_cores,
            requested_memory_bytes: 0,
            work_kind: WorkKind::Build,
        })
        .await
        .map_err(|err| MantledResponse::Error {
            message: format!("global build scheduler admission failed: {err}"),
        })
}

async fn dispatch_request(request: MantledRequest, state: Arc<Mutex<MantledState>>) -> MantledResponse {
    match request {
        MantledRequest::Ping => {
            let mut guard = state.lock().await;
            let dice = guard.dice.clone();
            let _ = guard.watcher.drain_events_digest_only(&dice);
            MantledResponse::Pong {
                version: MANTLED_VERSION.to_string(),
                pid: std::process::id(),
                dice_epoch: guard.effective_dice_epoch(),
                watched_dirs: guard.watcher.watched_dirs(),
                fleet_peers: guard.config.fleet_peers.clone(),
                sandbox_hash: guard.sandbox_hash.clone(),
                signing_pubkey_hex: guard.signing_pubkey_hex.clone(),
            }
        }
        MantledRequest::Status => {
            let mut guard = state.lock().await;
            let dice = guard.dice.clone();
            let _ = guard.watcher.drain_events_digest_only(&dice);
            MantledResponse::Status {
                version: MANTLED_VERSION.to_string(),
                pid: std::process::id(),
                dice_epoch: guard.effective_dice_epoch(),
                watched_dirs: guard.watcher.watched_dirs(),
                fleet_peers: guard.config.fleet_peers.clone(),
                sandbox_hash: guard.sandbox_hash.clone(),
                signing_pubkey_hex: guard.signing_pubkey_hex.clone(),
                scheduler_limits: guard.global_scheduler.limits(),
                scheduler_snapshot: guard.scheduler_snapshot(),
                jobserver_makeflags: guard.jobserver_makeflags(),
                jobserver_fifo_path: guard.jobserver.as_deref().map(|pool| pool.fifo_path().to_path_buf()),
                chunk_affinity_enabled: guard.config.chunk_affinity_enabled,
            }
        }
        MantledRequest::WatchDir { path } => {
            let mut guard = state.lock().await;
            match guard.watcher.watch_dir(&path) {
                Ok(()) => {
                    if let Ok(canonical) = fs::canonicalize(&path) {
                        guard.auto_watched_workspaces.insert(canonical);
                    }
                    MantledResponse::Watched {
                        path,
                        watched_dirs: guard.watcher.watched_dirs().len(),
                    }
                }
                Err(e) => MantledResponse::Error {
                    message: e.message().to_string(),
                },
            }
        }
        MantledRequest::Query { workspace, expr } => {
            let res = tokio::task::spawn_blocking(move || -> Result<(Vec<String>, Option<Vec<String>>), RunError> {
                let graph = BuildTargetGraph::from_cargo_workspace(&workspace)?;
                let qr = eval_graph_query(&graph, &expr)?;
                Ok((qr.targets.into_iter().collect(), qr.path_order))
            })
            .await;
            match res {
                Ok(Ok((targets, path_order))) => MantledResponse::QueryResult { targets, path_order },
                Ok(Err(e)) => MantledResponse::Error {
                    message: e.message().to_string(),
                },
                Err(e) => MantledResponse::Error {
                    message: format!("query worker panicked: {e}"),
                },
            }
        }
        MantledRequest::BuildWorkspace {
            workspace,
            out_dir,
            trace_out,
            full_link,
            stamp_provenance,
        } => {
            let out_lock = {
                let mut guard = state.lock().await;
                let key = normalize_out_dir_key(&out_dir);
                Arc::clone(guard.out_dir_locks.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
            };
            let _out_dir_guard = out_lock.lock().await;

            let (
                canonical_ws,
                was_auto_watched,
                prev_hashes,
                dice_epoch,
                sandbox_hash,
                signing_key,
                signing_pubkey_hex,
                global_scheduler,
                _build_env,
            ) = {
                let mut guard = state.lock().await;
                let dice = guard.dice.clone();
                if let Err(e) = guard.watcher.drain_events_digest_only(&dice) {
                    return MantledResponse::Error {
                        message: e.message().to_string(),
                    };
                }
                let canonical = match fs::canonicalize(&workspace) {
                    Ok(p) => p,
                    Err(e) => {
                        return MantledResponse::Error {
                            message: format!("canonicalize {}: {e}", workspace.display()),
                        };
                    }
                };
                let current_epoch = guard.effective_dice_epoch();
                let canonical_out = fs::canonicalize(&out_dir).unwrap_or_else(|_| out_dir.clone());
                let cache_key = (canonical.clone(), canonical_out, full_link, stamp_provenance);
                let is_watched = guard.auto_watched_workspaces.contains(&canonical);
                if is_watched
                    && let Some(cached) = guard.last_clean_builds.get(&cache_key)
                    && cached.dice_epoch == current_epoch
                    && cached.expected_binary_paths.iter().all(|p| p.is_file())
                {
                    let trace_ok = match (&trace_out, &cached.response) {
                        (None, _) => true,
                        (
                            Some(req_trace),
                            MantledResponse::BuildWorkspace {
                                trace_path: Some(cached_trace),
                                ..
                            },
                        ) => req_trace == cached_trace && req_trace.is_file(),
                        _ => false,
                    };
                    if trace_ok {
                        let mut fast_resp = cached.response.clone();
                        if let MantledResponse::BuildWorkspace {
                            compiled_rmeta,
                            compiled_rlibs,
                            linked_bins,
                            skipped_downstream_via_early_cutoff,
                            compiled_crates,
                            elapsed_ms,
                            dice_epoch: resp_epoch,
                            ..
                        } = &mut fast_resp
                        {
                            *compiled_rmeta = 0;
                            *compiled_rlibs = 0;
                            *linked_bins = 0;
                            *skipped_downstream_via_early_cutoff = 0;
                            compiled_crates.clear();
                            *elapsed_ms = 0;
                            *resp_epoch = current_epoch;
                        }
                        return fast_resp;
                    }
                }
                let prev = guard.prev_rmeta_hashes.get(&canonical).cloned().unwrap_or_default();
                let build_env = guard.build_environment_map();
                (
                    canonical,
                    is_watched,
                    prev,
                    current_epoch,
                    guard.sandbox_hash.clone(),
                    guard.signing_key.clone(),
                    guard.signing_pubkey_hex.clone(),
                    Arc::clone(&guard.global_scheduler),
                    build_env,
                )
            };

            let _slot_lease = match acquire_daemon_build_lease(
                &global_scheduler,
                format!("mantled:workspace:{}", canonical_ws.display()),
                1,
            )
            .await
            {
                Ok(lease) => lease,
                Err(resp) => return resp,
            };

            let out_dir_for_cache = out_dir.clone();
            if full_link {
                let ws_for_build = canonical_ws.clone();
                let build_res = tokio::task::spawn_blocking(move || {
                    build_cargo_workspace_full_pipelined_with_trace(
                        &ws_for_build,
                        &out_dir,
                        &prev_hashes,
                        trace_out.as_deref(),
                        stamp_provenance,
                        &sandbox_hash,
                        &signing_key,
                        &signing_pubkey_hex,
                    )
                })
                .await;

                match build_res {
                    Ok(Ok(outcome)) => {
                        let cp_dto = MantledCriticalPathReport::from(outcome.cp_report);
                        let critical_path_us = cp_dto.critical_path_us;
                        let report_json = serde_json::to_value(&outcome.full_report).unwrap_or(serde_json::Value::Null);
                        let expected_binary_paths: Vec<PathBuf> =
                            outcome.full_report.binary_outputs.values().cloned().collect();
                        let mut guard = state.lock().await;
                        insert_bounded(
                            &mut guard.prev_rmeta_hashes,
                            canonical_ws.clone(),
                            outcome.full_report.rmeta_hashes.clone(),
                            MAX_TRACKED_WORKSPACES,
                        );
                        guard.last_trace = Some(cp_dto);
                        let canonical_out = fs::canonicalize(&out_dir_for_cache).unwrap_or(out_dir_for_cache);
                        if canonical_out != canonical_ws && canonical_out.starts_with(&canonical_ws) {
                            guard.watcher.ignore_dir(&canonical_out);
                        }
                        if !was_auto_watched && guard.watcher.watch_dir(&canonical_ws).is_ok() {
                            guard.auto_watched_workspaces.insert(canonical_ws.clone());
                        }
                        let cache_epoch = if was_auto_watched {
                            dice_epoch
                        } else {
                            guard.effective_dice_epoch()
                        };
                        guard.persist_snapshot();
                        let response = MantledResponse::BuildWorkspace {
                            workspace_root: outcome.workspace_root,
                            crate_count: outcome.crate_count,
                            compiled_rmeta: outcome.full_report.compiled_rmeta,
                            compiled_rlibs: outcome.full_report.compiled_rlibs,
                            linked_bins: outcome.full_report.linked_bins,
                            skipped_downstream_via_early_cutoff: outcome.full_report.skipped_rmeta_via_early_cutoff,
                            skipped_unchanged: outcome.full_report.skipped_unchanged,
                            compiled_crates: Vec::new(),
                            rmeta_hashes: outcome.full_report.rmeta_hashes,
                            binary_outputs: outcome.full_report.binary_outputs,
                            stamped_binaries: outcome.stamped_binaries,
                            trace_path: outcome.trace_path,
                            critical_path_us,
                            elapsed_ms: outcome.elapsed_ms,
                            dice_epoch,
                            report: report_json,
                        };
                        let compact = compact_workspace_response_for_cache(&response);
                        insert_bounded(
                            &mut guard.last_clean_builds,
                            (canonical_ws, canonical_out, full_link, stamp_provenance),
                            CachedWorkspaceResult {
                                dice_epoch: cache_epoch,
                                response: compact,
                                expected_binary_paths,
                            },
                            MAX_CLEAN_BUILD_CACHE_ENTRIES,
                        );
                        response
                    }
                    Ok(Err(e)) => MantledResponse::Error {
                        message: e.message().to_string(),
                    },
                    Err(e) => MantledResponse::Error {
                        message: format!("full build worker panicked: {e}"),
                    },
                }
            } else {
                let ws_for_build = canonical_ws.clone();
                let build_res = tokio::task::spawn_blocking(move || {
                    build_cargo_workspace_pipelined_with_trace(
                        &ws_for_build,
                        &out_dir,
                        &prev_hashes,
                        trace_out.as_deref(),
                    )
                })
                .await;

                match build_res {
                    Ok(Ok((report, cp))) => {
                        let cp_dto = MantledCriticalPathReport::from(cp);
                        let report_json = serde_json::to_value(&report).unwrap_or(serde_json::Value::Null);
                        let mut guard = state.lock().await;
                        insert_bounded(
                            &mut guard.prev_rmeta_hashes,
                            canonical_ws.clone(),
                            report.rmeta_report.rmeta_hashes.clone(),
                            MAX_TRACKED_WORKSPACES,
                        );
                        guard.last_trace = Some(cp_dto);
                        let canonical_out = fs::canonicalize(&out_dir_for_cache).unwrap_or(out_dir_for_cache);
                        if canonical_out != canonical_ws && canonical_out.starts_with(&canonical_ws) {
                            guard.watcher.ignore_dir(&canonical_out);
                        }
                        if !was_auto_watched && guard.watcher.watch_dir(&canonical_ws).is_ok() {
                            guard.auto_watched_workspaces.insert(canonical_ws.clone());
                        }
                        let cache_epoch = if was_auto_watched {
                            dice_epoch
                        } else {
                            guard.effective_dice_epoch()
                        };
                        guard.persist_snapshot();
                        let response = MantledResponse::BuildWorkspace {
                            workspace_root: report.workspace_root,
                            crate_count: report.crate_count,
                            compiled_rmeta: report.rmeta_report.compiled_rmeta,
                            compiled_rlibs: 0,
                            linked_bins: 0,
                            skipped_downstream_via_early_cutoff: report
                                .rmeta_report
                                .skipped_downstream_via_early_cutoff,
                            skipped_unchanged: report.rmeta_report.skipped_unchanged,
                            compiled_crates: report.rmeta_report.compiled_crates,
                            rmeta_hashes: report.rmeta_report.rmeta_hashes,
                            binary_outputs: BTreeMap::new(),
                            stamped_binaries: Vec::new(),
                            trace_path: report.trace_path,
                            critical_path_us: report.critical_path_us,
                            elapsed_ms: report.elapsed_ms,
                            dice_epoch,
                            report: report_json,
                        };
                        let compact = compact_workspace_response_for_cache(&response);
                        insert_bounded(
                            &mut guard.last_clean_builds,
                            (canonical_ws, canonical_out, full_link, stamp_provenance),
                            CachedWorkspaceResult {
                                dice_epoch: cache_epoch,
                                response: compact,
                                expected_binary_paths: Vec::new(),
                            },
                            MAX_CLEAN_BUILD_CACHE_ENTRIES,
                        );
                        response
                    }
                    Ok(Err(e)) => MantledResponse::Error {
                        message: e.message().to_string(),
                    },
                    Err(e) => MantledResponse::Error {
                        message: format!("build worker panicked: {e}"),
                    },
                }
            }
        }
        MantledRequest::BuildCppAbi { manifest, out_dir } => {
            let out_lock = {
                let mut guard = state.lock().await;
                let key = normalize_out_dir_key(&out_dir);
                Arc::clone(guard.out_dir_locks.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
            };
            let _out_dir_guard = out_lock.lock().await;

            let (canonical_manifest, watch_root, was_auto_watched, dice_epoch, global_scheduler, _build_env) = {
                let mut guard = state.lock().await;
                let dice = guard.dice.clone();
                if let Err(e) = guard.watcher.drain_events_digest_only(&dice) {
                    return MantledResponse::Error {
                        message: e.message().to_string(),
                    };
                }
                let canonical = match fs::canonicalize(&manifest) {
                    Ok(p) => p,
                    Err(e) => {
                        return MantledResponse::Error {
                            message: format!("canonicalize {}: {e}", manifest.display()),
                        };
                    }
                };
                let watch_root = canonical
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."))
                    .to_path_buf();
                let current_epoch = guard.effective_dice_epoch();
                let canonical_out = fs::canonicalize(&out_dir).unwrap_or_else(|_| out_dir.clone());
                let cache_key = (canonical.clone(), canonical_out);
                let is_watched = guard.auto_watched_workspaces.contains(&watch_root);
                if is_watched
                    && let Some(cached) = guard.last_clean_cpp_builds.get(&cache_key)
                    && cached.dice_epoch == current_epoch
                    && cached.expected_binary_paths.iter().all(|p| p.is_file())
                {
                    return MantledResponse::BuildCppAbiResult {
                        compiled_libs: 0,
                        linked_bins: 0,
                        skipped_downstream_via_abi_cutoff: 0,
                        skipped_unchanged: cached.total_targets,
                        compiled_targets: Vec::new(),
                        binary_outputs: cached.binary_outputs.clone(),
                        elapsed_ms: 0,
                    };
                }
                let build_env = guard.build_environment_map();
                (canonical, watch_root, is_watched, current_epoch, Arc::clone(&guard.global_scheduler), build_env)
            };

            let _slot_lease = match acquire_daemon_build_lease(
                &global_scheduler,
                format!("mantled:cpp-abi:{}", canonical_manifest.display()),
                1,
            )
            .await
            {
                Ok(lease) => lease,
                Err(resp) => return resp,
            };

            let manifest_for_build = canonical_manifest.clone();
            let out_dir_for_cache = out_dir.clone();
            let build_res = tokio::task::spawn_blocking(move || {
                crate::cpp_abi_pipeline::execute_cpp_abi_manifest_file(&manifest_for_build, &out_dir)
            })
            .await;

            match build_res {
                Ok(Ok(report)) => {
                    let expected_binary_paths: Vec<PathBuf> = report.binary_outputs.values().cloned().collect();
                    let total_targets = report.compiled_libs
                        + report.linked_bins
                        + report.skipped_downstream_via_abi_cutoff
                        + report.skipped_unchanged;
                    let mut guard = state.lock().await;
                    let canonical_out = fs::canonicalize(&out_dir_for_cache).unwrap_or(out_dir_for_cache);
                    if canonical_out != watch_root && canonical_out.starts_with(&watch_root) {
                        guard.watcher.ignore_dir(&canonical_out);
                    }
                    if !was_auto_watched && guard.watcher.watch_dir(&watch_root).is_ok() {
                        guard.auto_watched_workspaces.insert(watch_root);
                    }
                    let cache_epoch = if was_auto_watched {
                        dice_epoch
                    } else {
                        guard.effective_dice_epoch()
                    };
                    insert_bounded(
                        &mut guard.last_clean_cpp_builds,
                        (canonical_manifest, canonical_out),
                        CachedCppAbiResult {
                            dice_epoch: cache_epoch,
                            total_targets,
                            binary_outputs: report.binary_outputs.clone(),
                            expected_binary_paths,
                        },
                        MAX_CLEAN_BUILD_CACHE_ENTRIES,
                    );
                    MantledResponse::BuildCppAbiResult {
                        compiled_libs: report.compiled_libs,
                        linked_bins: report.linked_bins,
                        skipped_downstream_via_abi_cutoff: report.skipped_downstream_via_abi_cutoff,
                        skipped_unchanged: report.skipped_unchanged,
                        compiled_targets: report.compiled_targets,
                        binary_outputs: report.binary_outputs,
                        elapsed_ms: report.elapsed_ms,
                    }
                }
                Ok(Err(e)) => MantledResponse::Error {
                    message: e.message().to_string(),
                },
                Err(e) => MantledResponse::Error {
                    message: format!("cpp abi build worker panicked: {e}"),
                },
            }
        }
        MantledRequest::BuildCargoFull { workspace, out_dir } => {
            let out_lock = {
                let mut guard = state.lock().await;
                let key = normalize_out_dir_key(&out_dir);
                Arc::clone(guard.out_dir_locks.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
            };
            let _out_dir_guard = out_lock.lock().await;

            let (canonical_ws, was_auto_watched, dice_epoch, global_scheduler, _build_env) = {
                let mut guard = state.lock().await;
                let dice = guard.dice.clone();
                if let Err(e) = guard.watcher.drain_events_digest_only(&dice) {
                    return MantledResponse::Error {
                        message: e.message().to_string(),
                    };
                }
                let canonical = match fs::canonicalize(&workspace) {
                    Ok(p) => p,
                    Err(e) => {
                        return MantledResponse::Error {
                            message: format!("canonicalize {}: {e}", workspace.display()),
                        };
                    }
                };
                let current_epoch = guard.effective_dice_epoch();
                let canonical_out = fs::canonicalize(&out_dir).unwrap_or_else(|_| out_dir.clone());
                let cache_key = (canonical.clone(), canonical_out);
                let is_watched = guard.auto_watched_workspaces.contains(&canonical);
                if is_watched
                    && let Some(cached) = guard.last_clean_cargo_full_builds.get(&cache_key)
                    && cached.dice_epoch == current_epoch
                    && cached.expected_binary_paths.iter().all(|p| p.is_file())
                {
                    return MantledResponse::BuildCargoFullResult {
                        executed_build_scripts: 0,
                        compiled_proc_macros: 0,
                        compiled_external_crates: 0,
                        compiled_workspace_libs: 0,
                        linked_bins: 0,
                        cas_hits: cached.total_actions,
                        binary_outputs: cached.binary_outputs.clone(),
                        elapsed_ms: 0,
                    };
                }
                let build_env = guard.build_environment_map();
                (canonical, is_watched, current_epoch, Arc::clone(&guard.global_scheduler), build_env)
            };

            let _slot_lease = match acquire_daemon_build_lease(
                &global_scheduler,
                format!("mantled:cargo-full:{}", canonical_ws.display()),
                1,
            )
            .await
            {
                Ok(lease) => lease,
                Err(resp) => return resp,
            };

            let ws_for_build = canonical_ws.clone();
            let out_dir_for_cache = out_dir.clone();
            let build_res = tokio::task::spawn_blocking(move || {
                let registry_dirs = crate::cargo_lock_lowering::discover_default_registry_dirs();
                crate::cargo_full_executor::execute_cargo_lock_workspace_build(&ws_for_build, &out_dir, &registry_dirs)
            })
            .await;

            match build_res {
                Ok(Ok(report)) => {
                    let expected_binary_paths: Vec<PathBuf> = report.binary_outputs.values().cloned().collect();
                    let total_actions = report.executed_build_scripts
                        + report.compiled_proc_macros
                        + report.compiled_external_crates
                        + report.compiled_workspace_libs
                        + report.linked_bins
                        + report.cas_hits;
                    let mut guard = state.lock().await;
                    let canonical_out = fs::canonicalize(&out_dir_for_cache).unwrap_or(out_dir_for_cache);
                    if canonical_out != canonical_ws && canonical_out.starts_with(&canonical_ws) {
                        guard.watcher.ignore_dir(&canonical_out);
                    }
                    if !was_auto_watched && guard.watcher.watch_dir(&canonical_ws).is_ok() {
                        guard.auto_watched_workspaces.insert(canonical_ws.clone());
                    }
                    let cache_epoch = if was_auto_watched {
                        dice_epoch
                    } else {
                        guard.effective_dice_epoch()
                    };
                    insert_bounded(
                        &mut guard.last_clean_cargo_full_builds,
                        (canonical_ws, canonical_out),
                        CachedCargoFullResult {
                            dice_epoch: cache_epoch,
                            total_actions,
                            binary_outputs: report.binary_outputs.clone(),
                            expected_binary_paths,
                        },
                        MAX_CLEAN_BUILD_CACHE_ENTRIES,
                    );
                    MantledResponse::BuildCargoFullResult {
                        executed_build_scripts: report.executed_build_scripts,
                        compiled_proc_macros: report.compiled_proc_macros,
                        compiled_external_crates: report.compiled_external_crates,
                        compiled_workspace_libs: report.compiled_workspace_libs,
                        linked_bins: report.linked_bins,
                        cas_hits: report.cas_hits,
                        binary_outputs: report.binary_outputs,
                        elapsed_ms: report.elapsed_ms,
                    }
                }
                Ok(Err(e)) => MantledResponse::Error {
                    message: e.message().to_string(),
                },
                Err(e) => MantledResponse::Error {
                    message: format!("cargo full build worker panicked: {e}"),
                },
            }
        }
        MantledRequest::LastTrace => {
            let guard = state.lock().await;
            MantledResponse::LastTrace {
                report: guard.last_trace.clone(),
            }
        }
        MantledRequest::Shutdown => {
            let guard = state.lock().await;
            guard.persist_snapshot();
            MantledResponse::ShutdownAck
        }
    }
}

/// Sends a single newline-delimited JSON-RPC request to a running `mantled`
/// daemon over `socket_path` and returns the parsed response.
pub async fn mantled_rpc_call(socket_path: &Path, request: &MantledRequest) -> Result<MantledResponse, RunError> {
    let stream = UnixStream::connect(socket_path)
        .await
        .map_err(|e| internal(format!("connect {}: {e}", socket_path.display())))?;
    let (reader, mut writer) = stream.into_split();

    let mut payload = serde_json::to_vec(request).map_err(|e| internal(format!("encode rpc request: {e}")))?;
    payload.push(b'\n');
    writer.write_all(&payload).await.map_err(|e| internal(format!("write rpc request: {e}")))?;
    writer.flush().await.map_err(|e| internal(format!("flush rpc request: {e}")))?;

    let mut lines = BufReader::with_capacity(RPC_BUF_READER_CAPACITY, reader);
    let mut line = String::new();
    let n = lines.read_line(&mut line).await.map_err(|e| internal(format!("read rpc response: {e}")))?;
    if n == 0 {
        return Err(internal("mantled closed connection without response"));
    }
    serde_json::from_str(line.trim()).map_err(|e| internal(format!("decode rpc response: {e}")))
}

/// Renders a `systemd --user` service unit file for the always-on `mantled` daemon.
pub fn render_mantled_systemd_unit(mantle_bin: &Path, socket_path: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=Mantle always-on build daemon (mantled)\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={} daemon --socket {}\n\
         Restart=on-failure\n\
         RestartSec=1\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        mantle_bin.display(),
        socket_path.display(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use super::*;

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn create_two_crate_workspace(root: &Path) {
        write_file(
            &root.join("Cargo.toml"),
            r#"[workspace]
resolver = "2"
members = ["lib_core", "app_bin"]
"#,
        );
        write_file(
            &root.join("lib_core/Cargo.toml"),
            r#"[package]
name = "lib_core"
version = "0.1.0"
edition = "2021"
"#,
        );
        write_file(
            &root.join("lib_core/src/lib.rs"),
            r#"pub fn answer() -> u32 {
    helper()
}

fn helper() -> u32 {
    41
}
"#,
        );
        write_file(
            &root.join("app_bin/Cargo.toml"),
            r#"[package]
name = "app_bin"
version = "0.1.0"
edition = "2021"

[dependencies]
lib_core = { path = "../lib_core" }
"#,
        );
        write_file(
            &root.join("app_bin/src/main.rs"),
            r#"fn main() {
    let _ = lib_core::answer();
}
"#,
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn inotify_touch_is_zero_epoch_bumps_and_real_edit_invalidates_exact_key() {
        let dir = tempfile::tempdir().unwrap();
        let canonical_dir = fs::canonicalize(dir.path()).unwrap();
        let file_a = canonical_dir.join("a.rs");
        let file_b = canonical_dir.join("b.rs");
        fs::write(&file_a, "pub fn a() -> u32 { 1 }\n").unwrap();
        fs::write(&file_b, "pub fn b() -> u32 { 2 }\n").unwrap();

        let engine = DiceEngine::new();
        let mut watcher = InotifyDiceWatcher::new().unwrap();
        let seed_report = watcher.watch_dir_and_seed(&canonical_dir, &engine).unwrap();
        assert_eq!(seed_report.changed.len(), 2);
        let epoch0 = engine.epoch();

        // Register a derived DICE node depending on file_a only.
        let key_a = DiceKey::FileContent(file_a.clone());
        let key_b = DiceKey::FileContent(file_b.clone());
        let eval_key = DiceKey::EvalNode("len-a".to_string());
        let runs = Arc::new(AtomicU64::new(0));
        let runs_c = Arc::clone(&runs);
        let key_a_c = key_a.clone();
        engine.register_compute(&eval_key, move |ctx| {
            let runs_c = Arc::clone(&runs_c);
            let key_a_c = key_a_c.clone();
            async move {
                runs_c.fetch_add(1, Ordering::SeqCst);
                let bytes = ctx.eval(&key_a_c).await?;
                Ok(bytes.len().to_string().into_bytes())
            }
        });
        assert_eq!(engine.eval(&eval_key).await.unwrap().as_slice(), b"24");
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // 1) `touch` (rewrite identical bytes + update mtime): must cause 0 epoch bumps.
        fs::write(&file_a, "pub fn a() -> u32 { 1 }\n").unwrap();
        let touch_report = watcher.drain_events_into_dice(&engine).unwrap();
        assert!(touch_report.changed.is_empty(), "touch must invalidate nothing: {touch_report:?}");
        assert_eq!(engine.epoch(), epoch0, "touch must not bump DICE epoch");
        engine.eval(&eval_key).await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // 2) Real content edit on file_a: instant epoch bump & exact key invalidation.
        fs::write(&file_a, "pub fn a() -> u32 { 999 }\n").unwrap();
        let edit_report = watcher.drain_events_into_dice(&engine).unwrap();
        assert_eq!(edit_report.changed, vec![key_a.clone()]);
        assert_eq!(engine.epoch(), epoch0 + 1);
        assert_eq!(engine.eval(&eval_key).await.unwrap().as_slice(), b"26");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        // Untouched file_b retains its original changed_at_epoch.
        assert_eq!(engine.snapshot(&key_b).unwrap().changed_at_epoch, epoch0);
    }

    #[test]
    fn synthesize_cargo_workspace_specs_zero_build_files() {
        let dir = tempfile::tempdir().unwrap();
        create_two_crate_workspace(dir.path());

        let specs = synthesize_cargo_workspace_pipelined_specs(dir.path()).unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].crate_name, "app_bin");
        assert_eq!(specs[0].crate_type, "bin");
        assert_eq!(specs[0].deps, vec!["lib_core"]);
        assert_eq!(specs[1].crate_name, "lib_core");
        assert_eq!(specs[1].crate_type, "lib");
        assert!(specs[1].deps.is_empty());
    }

    #[test]
    fn synthesize_cargo_workspace_glob_and_workspace_deps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_file(
            &root.join("Cargo.toml"),
            r#"[workspace]
resolver = "2"
members = ["crates/*"]

[workspace.package]
edition = "2024"

[workspace.dependencies]
core-lib = { path = "crates/core-lib" }
"#,
        );
        write_file(
            &root.join("crates/core-lib/Cargo.toml"),
            r#"[package]
name = "core-lib"
edition.workspace = true
"#,
        );
        write_file(&root.join("crates/core-lib/src/lib.rs"), "pub fn v() -> u32 { 7 }\n");
        write_file(
            &root.join("crates/cli-app/Cargo.toml"),
            r#"[package]
name = "cli-app"
edition.workspace = true

[dependencies]
core-lib = { workspace = true }
"#,
        );
        write_file(&root.join("crates/cli-app/src/main.rs"), "fn main() { let _ = core_lib::v(); }\n");

        let specs = synthesize_cargo_workspace_pipelined_specs(root).unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].crate_name, "cli_app");
        assert_eq!(specs[0].edition, "2024");
        assert_eq!(specs[0].deps, vec!["core_lib"]);
        assert_eq!(specs[1].crate_name, "core_lib");
        assert_eq!(specs[1].edition, "2024");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inotify_unseeded_watch_dir_touch_zero_epoch_bumps_then_real_edit_bumps() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(dir.path()).unwrap();
        let file = canonical.join("mod.rs");
        fs::write(&file, "pub const X: u32 = 1;\n").unwrap();

        let engine = DiceEngine::new();
        let mut watcher = InotifyDiceWatcher::new().unwrap();
        watcher.watch_dir(&canonical).unwrap();
        let epoch0 = engine.epoch();

        // Identical rewrite (`touch` equivalent): 0 epoch bumps.
        fs::write(&file, "pub const X: u32 = 1;\n").unwrap();
        let r1 = watcher.drain_events_into_dice(&engine).unwrap();
        assert!(r1.changed.is_empty());
        assert_eq!(engine.epoch(), epoch0);

        // Real edit: 1 epoch bump with exact DiceKey::FileContent.
        fs::write(&file, "pub const X: u32 = 2;\n").unwrap();
        let r2 = watcher.drain_events_into_dice(&engine).unwrap();
        assert_eq!(r2.changed, vec![DiceKey::FileContent(file)]);
        assert_eq!(engine.epoch(), epoch0 + 1);
    }

    #[test]
    fn render_systemd_unit_contains_exec_start_and_socket() {
        let unit =
            render_mantled_systemd_unit(Path::new("/usr/local/bin/mantle"), Path::new("/run/user/1000/mantled.sock"));
        assert!(unit.contains("ExecStart=/usr/local/bin/mantle daemon --socket /run/user/1000/mantled.sock"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn live_mantled_rpc_zero_build_file_workspace_with_early_cutoff_and_trace() {
        let tmp = tempfile::tempdir().unwrap();
        let ws_root = tmp.path().join("ws");
        let out_dir = tmp.path().join("out");
        let trace_path = tmp.path().join("traces/build.trace.json");
        let socket_path = tmp.path().join("mantled.sock");
        create_two_crate_workspace(&ws_root);

        let mut cfg = MantledConfig::new(socket_path.clone());
        cfg.fleet_peers = vec!["peer-a".to_string()];
        let handle = start_mantled_daemon(cfg).await.unwrap();

        // 1) Ping
        let ping = mantled_rpc_call(&socket_path, &MantledRequest::Ping).await.unwrap();
        match ping {
            MantledResponse::Pong {
                version,
                pid,
                dice_epoch,
                watched_dirs,
                fleet_peers,
                sandbox_hash,
                signing_pubkey_hex,
            } => {
                assert!(!version.is_empty());
                assert_eq!(pid, std::process::id());
                assert_eq!(dice_epoch, 0);
                assert!(watched_dirs.is_empty());
                assert_eq!(fleet_peers, vec!["peer-a"]);
                assert!(sandbox_hash.starts_with("blake3:"));
                assert_eq!(signing_pubkey_hex.len(), 64);
            }
            other => panic!("expected Pong, got {other:?}"),
        }

        // 2) WatchDir
        let watched =
            mantled_rpc_call(&socket_path, &MantledRequest::WatchDir { path: ws_root.clone() }).await.unwrap();
        match watched {
            MantledResponse::Watched { watched_dirs, .. } => {
                assert!(watched_dirs >= 3, "expected workspace root + member dirs watched, got {watched_dirs}");
            }
            other => panic!("expected Watched, got {other:?}"),
        }

        // 3) Cold BuildWorkspace
        let cold = mantled_rpc_call(&socket_path, &MantledRequest::BuildWorkspace {
            workspace: ws_root.clone(),
            out_dir: out_dir.clone(),
            trace_out: Some(trace_path.clone()),
            full_link: false,
            stamp_provenance: false,
        })
        .await
        .unwrap();
        match cold {
            MantledResponse::BuildWorkspace {
                crate_count,
                compiled_rmeta,
                skipped_downstream_via_early_cutoff,
                critical_path_us,
                ..
            } => {
                assert_eq!(crate_count, 2);
                assert_eq!(compiled_rmeta, 2);
                assert_eq!(skipped_downstream_via_early_cutoff, 0);
                assert!(critical_path_us > 0);
            }
            other => panic!("expected cold BuildWorkspace, got {other:?}"),
        }
        assert!(trace_path.is_file(), "Perfetto trace.json must be written");

        // 4) Edit private body in lib_core/src/lib.rs (same line count & signature)
        write_file(
            &ws_root.join("lib_core/src/lib.rs"),
            r#"pub fn answer() -> u32 {
    helper()
}

fn helper() -> u32 {
    42
}
"#,
        );

        // 5) Warm BuildWorkspace: inotify bumps DICE epoch + daemon RAM prev_rmeta_hashes
        // gives automatic .rmeta early cutoff on app_bin!
        let warm = mantled_rpc_call(&socket_path, &MantledRequest::BuildWorkspace {
            workspace: ws_root.clone(),
            out_dir: out_dir.clone(),
            trace_out: Some(trace_path.clone()),
            full_link: false,
            stamp_provenance: false,
        })
        .await
        .unwrap();
        match warm {
            MantledResponse::BuildWorkspace {
                compiled_rmeta,
                skipped_downstream_via_early_cutoff,
                compiled_crates,
                dice_epoch,
                trace_path: returned_trace,
                ..
            } => {
                assert_eq!(compiled_rmeta, 1);
                assert_eq!(compiled_crates, vec!["lib_core"]);
                assert!(
                    skipped_downstream_via_early_cutoff >= 1,
                    "expected app_bin skipped via early cutoff, got {skipped_downstream_via_early_cutoff}"
                );
                assert!(dice_epoch >= 1, "expected inotify edit to bump DICE epoch");
                assert_eq!(returned_trace.as_deref(), Some(trace_path.as_path()));
            }
            other => panic!("expected warm BuildWorkspace, got {other:?}"),
        }

        // Verify Perfetto/Chrome trace.json is valid JSON with traceEvents
        let trace_json: serde_json::Value = serde_json::from_slice(&fs::read(&trace_path).unwrap()).unwrap();
        assert!(trace_json["traceEvents"].as_array().is_some_and(|a| !a.is_empty()));

        // 6) LastTrace
        let last_trace = mantled_rpc_call(&socket_path, &MantledRequest::LastTrace).await.unwrap();
        match last_trace {
            MantledResponse::LastTrace { report: Some(cp) } => {
                assert_eq!(cp.total_spans, 3);
                assert!(cp.cache_hit_count >= 1);
                assert!(cp.critical_path_us > 0);
            }
            other => panic!("expected LastTrace(Some), got {other:?}"),
        }

        // 7) Query
        let query = mantled_rpc_call(&socket_path, &MantledRequest::Query {
            workspace: ws_root.clone(),
            expr: "deps(//app_bin:app_bin)".to_string(),
        })
        .await
        .unwrap();
        match query {
            MantledResponse::QueryResult { targets, .. } => {
                assert!(targets.contains(&"//app_bin:app_bin".to_string()));
                assert!(targets.contains(&"//lib_core:lib_core".to_string()));
            }
            other => panic!("expected QueryResult, got {other:?}"),
        }

        // 8) Shutdown
        let ack = mantled_rpc_call(&socket_path, &MantledRequest::Shutdown).await.unwrap();
        assert!(matches!(ack, MantledResponse::ShutdownAck));
        handle.shutdown().await.unwrap();
        assert!(!socket_path.exists(), "socket file must be removed on shutdown");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn live_mantled_full_link_and_slsa4_provenance_stamping() {
        use std::process::Command;

        use crate::binary_provenance_verify::BinaryVerifyPolicy;
        use crate::binary_provenance_verify::verify_elf_provenance_offline;

        let tmp = tempfile::tempdir().unwrap();
        let ws_root = tmp.path().join("ws");
        let out_dir = tmp.path().join("out");
        let socket_path = tmp.path().join("mantled.sock");
        create_two_crate_workspace(&ws_root);
        // Make app_bin print lib_core::answer() so we verify real execution output.
        write_file(
            &ws_root.join("app_bin/src/main.rs"),
            "fn main() { println!(\"answer={}\", lib_core::answer()); }\n",
        );

        let cfg = MantledConfig::new(socket_path.clone());
        let handle = start_mantled_daemon(cfg).await.unwrap();

        let (pubkey_hex, sandbox_hash) = match mantled_rpc_call(&socket_path, &MantledRequest::Ping).await.unwrap() {
            MantledResponse::Pong {
                signing_pubkey_hex,
                sandbox_hash,
                ..
            } => (signing_pubkey_hex, sandbox_hash),
            other => panic!("expected Pong, got {other:?}"),
        };
        assert_eq!(pubkey_hex.len(), 64);

        let resp = mantled_rpc_call(&socket_path, &MantledRequest::BuildWorkspace {
            workspace: ws_root.clone(),
            out_dir: out_dir.clone(),
            trace_out: None,
            full_link: true,
            stamp_provenance: true,
        })
        .await
        .unwrap();

        let bin_path = match resp {
            MantledResponse::BuildWorkspace {
                compiled_rmeta,
                compiled_rlibs,
                linked_bins,
                binary_outputs,
                stamped_binaries,
                ..
            } => {
                assert_eq!(compiled_rmeta, 1);
                assert_eq!(compiled_rlibs, 1);
                assert_eq!(linked_bins, 1);
                let path = binary_outputs.get("app_bin").expect("app_bin in binary_outputs").clone();
                assert_eq!(stamped_binaries, vec![path.clone()]);
                path
            }
            other => panic!("expected BuildWorkspace, got {other:?}"),
        };

        // Verify offline SLSA-4 provenance with min_quorum == 1.
        let policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![pubkey_hex],
            min_quorum: 1,
            expected_sandbox_hash: Some(sandbox_hash),
            expected_source_blake3: None,
        };
        let verify_report = verify_elf_provenance_offline(&bin_path, &policy).unwrap();
        assert!(verify_report.verified, "provenance verification failed: {verify_report:?}");
        assert_eq!(verify_report.valid_trusted_signers, vec!["mantled"]);

        // Execute the stamped binary and verify stdout.
        let run = Command::new(&bin_path).output().unwrap();
        assert!(run.status.success(), "stamped binary failed to execute: {run:?}");
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "answer=41");

        handle.shutdown().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn live_mantled_cross_restart_snapshot_zero_recompiles() {
        let tmp = tempfile::tempdir().unwrap();
        let ws_root = tmp.path().join("ws");
        let out_dir = tmp.path().join("out");
        let socket_path = tmp.path().join("mantled.sock");
        let snapshot_path = tmp.path().join("state/mantled-snapshot.json");
        create_two_crate_workspace(&ws_root);

        // 1) Start daemon #1 with explicit snapshot_path.
        let mut cfg1 = MantledConfig::new(socket_path.clone());
        cfg1.snapshot_path = Some(snapshot_path.clone());
        let handle1 = start_mantled_daemon(cfg1).await.unwrap();

        let pubkey1 = match mantled_rpc_call(&socket_path, &MantledRequest::Ping).await.unwrap() {
            MantledResponse::Pong { signing_pubkey_hex, .. } => signing_pubkey_hex,
            other => panic!("expected Pong, got {other:?}"),
        };

        let cold = mantled_rpc_call(&socket_path, &MantledRequest::BuildWorkspace {
            workspace: ws_root.clone(),
            out_dir: out_dir.clone(),
            trace_out: None,
            full_link: true,
            stamp_provenance: true,
        })
        .await
        .unwrap();
        match cold {
            MantledResponse::BuildWorkspace {
                compiled_rmeta,
                compiled_rlibs,
                linked_bins,
                ..
            } => {
                assert_eq!(compiled_rmeta, 1);
                assert_eq!(compiled_rlibs, 1);
                assert_eq!(linked_bins, 1);
            }
            other => panic!("expected cold BuildWorkspace, got {other:?}"),
        }

        // Shutdown daemon #1 cleanly.
        let ack = mantled_rpc_call(&socket_path, &MantledRequest::Shutdown).await.unwrap();
        assert!(matches!(ack, MantledResponse::ShutdownAck));
        handle1.shutdown().await.unwrap();
        assert!(snapshot_path.is_file(), "snapshot must be persisted on disk");

        // 2) Restart daemon #2 pointing at the SAME snapshot_path.
        let mut cfg2 = MantledConfig::new(socket_path.clone());
        cfg2.snapshot_path = Some(snapshot_path.clone());
        let handle2 = start_mantled_daemon(cfg2).await.unwrap();

        let pubkey2 = match mantled_rpc_call(&socket_path, &MantledRequest::Ping).await.unwrap() {
            MantledResponse::Pong { signing_pubkey_hex, .. } => signing_pubkey_hex,
            other => panic!("expected Pong, got {other:?}"),
        };
        assert_eq!(pubkey1, pubkey2, "signing key must persist across daemon restarts");

        // Very first build after restart must achieve 0 recompiles and 0 re-links!
        let post_restart = mantled_rpc_call(&socket_path, &MantledRequest::BuildWorkspace {
            workspace: ws_root.clone(),
            out_dir: out_dir.clone(),
            trace_out: None,
            full_link: true,
            stamp_provenance: false,
        })
        .await
        .unwrap();
        match post_restart {
            MantledResponse::BuildWorkspace {
                compiled_rmeta,
                compiled_rlibs,
                linked_bins,
                ..
            } => {
                assert_eq!(compiled_rmeta, 0, "expected 0 rmeta compiles after restart");
                assert_eq!(compiled_rlibs, 0, "expected 0 rlib compiles after restart");
                assert_eq!(linked_bins, 0, "expected 0 binary re-links after restart");
            }
            other => panic!("expected post-restart BuildWorkspace, got {other:?}"),
        }

        handle2.shutdown().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn auto_inotify_noop_fast_path_is_sub_millisecond_and_invalidates_on_edit() {
        use std::process::Command;

        let tmp = tempfile::tempdir().unwrap();
        let ws_root = tmp.path().join("ws");
        let out_dir = tmp.path().join("out");
        let socket_path = tmp.path().join("mantled.sock");
        create_two_crate_workspace(&ws_root);
        write_file(
            &ws_root.join("app_bin/src/main.rs"),
            "fn main() { println!(\"answer={}\", lib_core::answer()); }\n",
        );

        let cfg = MantledConfig::new(socket_path.clone());
        let handle = start_mantled_daemon(cfg).await.unwrap();

        let req = MantledRequest::BuildWorkspace {
            workspace: ws_root.clone(),
            out_dir: out_dir.clone(),
            trace_out: None,
            full_link: true,
            stamp_provenance: false,
        };

        // 1) Cold build WITHOUT calling `watch_dir` first — daemon auto-registers inotify watches!
        let cold = mantled_rpc_call(&socket_path, &req).await.unwrap();
        let (bin_path, epoch0) = match cold {
            MantledResponse::BuildWorkspace {
                compiled_rmeta,
                compiled_rlibs,
                linked_bins,
                binary_outputs,
                dice_epoch,
                ..
            } => {
                assert_eq!(compiled_rmeta, 1);
                assert_eq!(compiled_rlibs, 1);
                assert_eq!(linked_bins, 1);
                (binary_outputs["app_bin"].clone(), dice_epoch)
            }
            other => panic!("expected cold BuildWorkspace, got {other:?}"),
        };
        let run1 = Command::new(&bin_path).output().unwrap();
        assert!(run1.status.success());
        assert_eq!(String::from_utf8_lossy(&run1.stdout).trim(), "answer=41");

        // 2) Immediate second call hits the auto-inotify fast path (`elapsed_ms == 0`, 0 compiles/links)!
        let fast_start = Instant::now();
        let noop = mantled_rpc_call(&socket_path, &req).await.unwrap();
        let fast_elapsed = fast_start.elapsed();
        match noop {
            MantledResponse::BuildWorkspace {
                compiled_rmeta,
                compiled_rlibs,
                linked_bins,
                elapsed_ms,
                dice_epoch,
                ..
            } => {
                assert_eq!(compiled_rmeta, 0);
                assert_eq!(compiled_rlibs, 0);
                assert_eq!(linked_bins, 0);
                assert_eq!(elapsed_ms, 0, "fast path must report 0 ms build time");
                assert_eq!(dice_epoch, epoch0);
            }
            other => panic!("expected fast-path BuildWorkspace, got {other:?}"),
        }
        assert!(fast_elapsed.as_millis() < 50, "expected fast-path RPC to complete rapidly, took {fast_elapsed:?}");

        // 3) mtime-only `touch` (rewrite identical bytes): STILL hits fast path with 0 epoch bumps!
        let lib_rs = ws_root.join("lib_core/src/lib.rs");
        let original = fs::read_to_string(&lib_rs).unwrap();
        fs::write(&lib_rs, &original).unwrap();
        let touch_resp = mantled_rpc_call(&socket_path, &req).await.unwrap();
        match touch_resp {
            MantledResponse::BuildWorkspace {
                compiled_rmeta,
                compiled_rlibs,
                linked_bins,
                elapsed_ms,
                dice_epoch,
                ..
            } => {
                assert_eq!(compiled_rmeta, 0);
                assert_eq!(compiled_rlibs, 0);
                assert_eq!(linked_bins, 0);
                assert_eq!(elapsed_ms, 0, "touch-only edit must still hit fast path");
                assert_eq!(dice_epoch, epoch0, "touch must not bump dice_epoch");
            }
            other => panic!("expected touch fast-path BuildWorkspace, got {other:?}"),
        }

        // 4) Real edit invalidates the cache, bumps dice_epoch, rebuilds, and updates `app_bin`!
        write_file(
            &lib_rs,
            r#"pub fn answer() -> u32 {
    helper()
}

fn helper() -> u32 {
    99
}
"#,
        );
        let edited = mantled_rpc_call(&socket_path, &req).await.unwrap();
        match edited {
            MantledResponse::BuildWorkspace {
                compiled_rmeta,
                compiled_rlibs,
                linked_bins,
                dice_epoch,
                ..
            } => {
                assert_eq!(compiled_rmeta, 1);
                assert_eq!(compiled_rlibs, 1);
                assert_eq!(linked_bins, 1);
                assert!(dice_epoch > epoch0, "real edit must bump dice_epoch");
            }
            other => panic!("expected edited BuildWorkspace, got {other:?}"),
        }
        let run2 = Command::new(&bin_path).output().unwrap();
        assert!(run2.status.success());
        assert_eq!(String::from_utf8_lossy(&run2.stdout).trim(), "answer=99");

        handle.shutdown().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn live_mantled_cpp_abi_build_and_sub_ms_noop() {
        use std::process::Command;

        use crate::cpp_abi_pipeline::CppAbiManifest;
        use crate::cpp_abi_pipeline::CppBinSpec;
        use crate::cpp_abi_pipeline::CppSharedLibSpec;

        let tmp = tempfile::tempdir().unwrap();
        let ws_root = tmp.path().join("cpp_ws");
        let src_dir = ws_root.join("src");
        let inc_dir = ws_root.join("include");
        let out_dir = tmp.path().join("out");
        let socket_path = tmp.path().join("mantled.sock");
        let manifest_path = ws_root.join("cpp_manifest.json");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&inc_dir).unwrap();

        write_file(&inc_dir.join("core.hpp"), "#pragma once\nextern \"C\" int core_val(int x);\n");
        let core_cpp = src_dir.join("core.cpp");
        let app_cpp = src_dir.join("app.cpp");
        write_file(
            &core_cpp,
            "#include <string>\n#include <vector>\n#include \"core.hpp\"\nextern \"C\" int core_val(int x) { std::vector<int> v={x, 10}; return v[0] + v[1]; }\n",
        );
        write_file(
            &app_cpp,
            "#include <string>\n#include <vector>\n#include <cstdio>\n#include \"core.hpp\"\nint main() { std::printf(\"cpp=%d\\n\", core_val(32)); return 0; }\n",
        );

        let flags = vec!["-std=c++20".to_string(), "-O2".to_string()];
        let manifest = CppAbiManifest {
            libs: vec![CppSharedLibSpec {
                name: "core".to_string(),
                sources: vec![core_cpp.clone()],
                include_dirs: vec![inc_dir.clone()],
                dep_libs: vec![],
                cflags: flags.clone(),
            }],
            bins: vec![CppBinSpec {
                name: "app_bin".to_string(),
                sources: vec![app_cpp],
                include_dirs: vec![inc_dir],
                dep_libs: vec!["core".to_string()],
                cflags: flags,
            }],
        };
        fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();

        let cfg = MantledConfig::new(socket_path.clone());
        let handle = start_mantled_daemon(cfg).await.unwrap();

        let req = MantledRequest::BuildCppAbi {
            manifest: manifest_path.clone(),
            out_dir: out_dir.clone(),
        };

        // 1) Cold RPC build
        let cold = mantled_rpc_call(&socket_path, &req).await.unwrap();
        let bin_path = match cold {
            MantledResponse::BuildCppAbiResult {
                compiled_libs,
                linked_bins,
                binary_outputs,
                ..
            } => {
                assert_eq!(compiled_libs, 1);
                assert_eq!(linked_bins, 1);
                binary_outputs["app_bin"].clone()
            }
            other => panic!("expected cold BuildCppAbiResult, got {other:?}"),
        };
        let run1 = Command::new(&bin_path).output().unwrap();
        assert!(run1.status.success());
        assert_eq!(String::from_utf8_lossy(&run1.stdout).trim(), "cpp=42");

        // 2) Immediate clean no-op hits auto-inotify fast path (<1 ms, elapsed_ms == 0)!
        let fast_start = Instant::now();
        let noop = mantled_rpc_call(&socket_path, &req).await.unwrap();
        let fast_elapsed = fast_start.elapsed();
        match noop {
            MantledResponse::BuildCppAbiResult {
                compiled_libs,
                linked_bins,
                skipped_downstream_via_abi_cutoff,
                skipped_unchanged,
                compiled_targets,
                elapsed_ms,
                ..
            } => {
                assert_eq!(compiled_libs, 0);
                assert_eq!(linked_bins, 0);
                assert_eq!(skipped_downstream_via_abi_cutoff, 0);
                assert_eq!(skipped_unchanged, 2);
                assert!(compiled_targets.is_empty());
                assert_eq!(elapsed_ms, 0, "clean C++ no-op must hit sub-ms fast path");
            }
            other => panic!("expected fast-path BuildCppAbiResult, got {other:?}"),
        }
        assert!(
            fast_elapsed.as_millis() < 50,
            "expected fast-path C++ RPC to complete rapidly, took {fast_elapsed:?}"
        );

        // 3) Private .cpp edit invalidates cache, rebuilds only core, cuts off app_bin!
        write_file(
            &core_cpp,
            "#include <string>\n#include <vector>\n#include \"core.hpp\"\nextern \"C\" int core_val(int x) { std::vector<int> v={x, 68}; return v[0] + v[1]; }\n",
        );
        let edited = mantled_rpc_call(&socket_path, &req).await.unwrap();
        match edited {
            MantledResponse::BuildCppAbiResult {
                compiled_libs,
                linked_bins,
                skipped_downstream_via_abi_cutoff,
                ..
            } => {
                assert_eq!(compiled_libs, 1);
                assert_eq!(linked_bins, 0);
                assert_eq!(skipped_downstream_via_abi_cutoff, 1);
            }
            other => panic!("expected edited BuildCppAbiResult, got {other:?}"),
        }
        let run2 = Command::new(&bin_path).output().unwrap();
        assert!(run2.status.success());
        assert_eq!(String::from_utf8_lossy(&run2.stdout).trim(), "cpp=100");

        handle.shutdown().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn live_mantled_cargo_full_build_and_sub_ms_noop() {
        use std::process::Command;

        let tmp = tempfile::tempdir().unwrap();
        let ws_root = tmp.path().join("cargo_ws");
        let out_dir = tmp.path().join("out");
        let socket_path = tmp.path().join("mantled.sock");
        create_two_crate_workspace(&ws_root);
        write_file(&ws_root.join("app_bin/src/main.rs"), "fn main() { println!(\"full={}\", lib_core::answer()); }\n");
        write_file(
            &ws_root.join("Cargo.lock"),
            r#"version = 4

[[package]]
name = "lib_core"
version = "0.1.0"

[[package]]
name = "app_bin"
version = "0.1.0"
dependencies = [
 "lib_core",
]
"#,
        );

        let cfg = MantledConfig::new(socket_path.clone());
        let handle = start_mantled_daemon(cfg).await.unwrap();

        let req = MantledRequest::BuildCargoFull {
            workspace: ws_root.clone(),
            out_dir: out_dir.clone(),
        };

        // 1) Cold BuildCargoFull RPC
        let cold = mantled_rpc_call(&socket_path, &req).await.unwrap();
        let bin_path = match cold {
            MantledResponse::BuildCargoFullResult {
                compiled_workspace_libs,
                linked_bins,
                binary_outputs,
                ..
            } => {
                assert_eq!(compiled_workspace_libs, 1);
                assert_eq!(linked_bins, 1);
                binary_outputs["app_bin"].clone()
            }
            other => panic!("expected cold BuildCargoFullResult, got {other:?}"),
        };
        let run1 = Command::new(&bin_path).output().unwrap();
        assert!(run1.status.success());
        assert_eq!(String::from_utf8_lossy(&run1.stdout).trim(), "full=41");

        // 2) Immediate clean no-op hits auto-inotify fast path (`elapsed_ms == 0`)!
        let fast_start = Instant::now();
        let noop = mantled_rpc_call(&socket_path, &req).await.unwrap();
        let fast_elapsed = fast_start.elapsed();
        match noop {
            MantledResponse::BuildCargoFullResult {
                executed_build_scripts,
                compiled_proc_macros,
                compiled_external_crates,
                compiled_workspace_libs,
                linked_bins,
                cas_hits,
                elapsed_ms,
                ..
            } => {
                assert_eq!(executed_build_scripts, 0);
                assert_eq!(compiled_proc_macros, 0);
                assert_eq!(compiled_external_crates, 0);
                assert_eq!(compiled_workspace_libs, 0);
                assert_eq!(linked_bins, 0);
                assert!(cas_hits >= 2);
                assert_eq!(elapsed_ms, 0, "clean CargoFull no-op must hit sub-ms fast path");
            }
            other => panic!("expected fast-path BuildCargoFullResult, got {other:?}"),
        }
        assert!(
            fast_elapsed.as_millis() < 50,
            "expected fast-path CargoFull RPC to complete rapidly, took {fast_elapsed:?}"
        );

        // 3) Real edit invalidates fast-path cache and updates binary output!
        write_file(&ws_root.join("lib_core/src/lib.rs"), "pub fn answer() -> u32 { 77 }\n");
        let edited = mantled_rpc_call(&socket_path, &req).await.unwrap();
        match edited {
            MantledResponse::BuildCargoFullResult {
                compiled_workspace_libs,
                linked_bins,
                ..
            } => {
                assert_eq!(compiled_workspace_libs, 1);
                assert_eq!(linked_bins, 1);
            }
            other => panic!("expected edited BuildCargoFullResult, got {other:?}"),
        }
        let run2 = Command::new(&bin_path).output().unwrap();
        assert!(run2.status.success());
        assert_eq!(String::from_utf8_lossy(&run2.stdout).trim(), "full=77");

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_same_out_dir_builds_serialize_without_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let ws_root = tmp.path().join("ws");
        let out_dir = tmp.path().join("out");
        let socket_path = tmp.path().join("mantled.sock");

        write_file(&ws_root.join("Cargo.toml"), "[workspace]\nmembers = [\"c0\", \"app_bin\"]\nresolver = \"2\"\n");
        write_file(
            &ws_root.join("c0/Cargo.toml"),
            "[package]\nname = \"c0\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(&ws_root.join("c0/src/lib.rs"), "pub fn c0() -> u64 { 123 }\n");
        write_file(
            &ws_root.join("app_bin/Cargo.toml"),
            "[package]\nname = \"app_bin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nc0 = { path = \"../c0\" }\n",
        );
        write_file(&ws_root.join("app_bin/src/main.rs"), "fn main() { println!(\"val={}\", c0::c0()); }\n");

        let cfg = MantledConfig::new(socket_path.clone());
        let handle = start_mantled_daemon(cfg).await.unwrap();

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let sock = socket_path.clone();
            let ws = ws_root.clone();
            let out = out_dir.clone();
            tasks.push(tokio::spawn(async move {
                mantled_rpc_call(&sock, &MantledRequest::BuildWorkspace {
                    workspace: ws,
                    out_dir: out,
                    trace_out: None,
                    full_link: true,
                    stamp_provenance: false,
                })
                .await
            }));
        }

        for t in tasks {
            let resp = t.await.unwrap().unwrap();
            match resp {
                MantledResponse::BuildWorkspace { .. } => {}
                other => panic!("concurrent BuildWorkspace failed: {other:?}"),
            }
        }

        let run = std::process::Command::new(out_dir.join("app_bin")).output().unwrap();
        assert!(run.status.success());
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "val=123");

        handle.shutdown().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn mantled_socket_enforces_0600_mode_peercred_uid_and_bounded_rpc_line() {
        let tmp = tempfile::tempdir().unwrap();
        let socket_path = tmp.path().join("mantled-hardened.sock");

        let cfg = MantledConfig::new(socket_path.clone());
        let handle = start_mantled_daemon(cfg).await.unwrap();

        // 1. Socket permissions must be 0o600 by default.
        let mode = fs::metadata(&socket_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mantled unix socket must default to 0o600, got {:o}", mode);

        // 2. Oversized line without '\n' must fail closed without OOM or hang!
        let mut client = UnixStream::connect(&socket_path).await.unwrap();
        let oversized = vec![b'A'; MAX_RPC_LINE_BYTES + 4096];
        let _ = client.write_all(&oversized).await;
        let _ = client.flush().await;
        let mut resp_bytes = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut resp_bytes))
            .await
            .expect("oversized line must fail closed promptly");
        let resp_str = String::from_utf8_lossy(&resp_bytes);
        assert!(
            resp_str.contains("exceeds maximum limit") || resp_bytes.is_empty(),
            "unexpected oversized response: {resp_str}"
        );

        // 3. Daemon remains healthy for legitimate Ping after oversized line attack.
        let pong = mantled_rpc_call(&socket_path, &MantledRequest::Ping).await.unwrap();
        assert!(matches!(pong, MantledResponse::Pong { .. }));

        handle.shutdown().await.unwrap();

        // 4. Unauthorized UID allowlist rejects peer immediately via SO_PEERCRED.
        let denied_sock = tmp.path().join("mantled-denied.sock");
        let mut denied_cfg = MantledConfig::new(denied_sock.clone());
        let my_uid = unsafe { libc::geteuid() };
        denied_cfg.allowed_uids = Some(vec![my_uid.wrapping_add(10_000)]);
        let denied_handle = start_mantled_daemon(denied_cfg).await.unwrap();
        let err = mantled_rpc_call(&denied_sock, &MantledRequest::Ping).await;
        assert!(err.is_err(), "peer UID outside allowlist must be rejected via SO_PEERCRED");
        denied_handle.shutdown().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn mantled_global_scheduler_slot_lease_status_and_jobserver_env() {
        let tmp = tempfile::tempdir().unwrap();
        let ws_root = tmp.path().join("ws");
        let out_dir = tmp.path().join("out");
        let socket_path = tmp.path().join("state/mantled.sock");
        create_two_crate_workspace(&ws_root);

        let mut cfg = MantledConfig::new(socket_path.clone());
        cfg.max_jobs = Some(1);
        cfg.cores = Some(3);
        cfg.max_substitution_jobs = Some(4);
        cfg.max_memory_bytes = Some(2 * 1024 * 1024 * 1024);

        let handle = start_mantled_daemon(cfg).await.unwrap();

        // 1) Status RPC exposes scheduler limits, live snapshot, and active 0o600 jobserver FIFO.
        let status = mantled_rpc_call(&socket_path, &MantledRequest::Status).await.unwrap();
        let (makeflags, fifo_path) = match status {
            MantledResponse::Status {
                scheduler_limits,
                scheduler_snapshot,
                jobserver_makeflags,
                jobserver_fifo_path,
                ..
            } => {
                assert_eq!(scheduler_limits.max_jobs, 1);
                assert_eq!(scheduler_limits.max_cores, 3);
                assert_eq!(scheduler_limits.max_substitution_jobs, 4);
                assert_eq!(scheduler_limits.max_memory_bytes, 2 * 1024 * 1024 * 1024);
                assert_eq!(scheduler_snapshot.active_jobs, 0);
                assert_eq!(scheduler_snapshot.queued_waiters, 0);
                assert_eq!(scheduler_snapshot.total_admitted, 0);
                let mf = jobserver_makeflags.expect("jobserver MAKEFLAGS must be active");
                let fp = jobserver_fifo_path.expect("jobserver FIFO path must be active");
                assert_eq!(mf, format!("--jobserver-auth=fifo:{}", fp.display()));
                assert!(fp.exists());
                assert_eq!(fp.parent(), socket_path.parent());
                let mode = fs::metadata(&fp).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "jobserver FIFO must be 0o600, got {:o}", mode);
                (mf, fp)
            }
            other => panic!("expected Status response, got {other:?}"),
        };

        // 2) Build environment map and inject_jobserver_env populate MAKEFLAGS and CARGO_MAKEFLAGS.
        let env = handle.build_environment_map();
        assert_eq!(env.get("MAKEFLAGS").map(String::as_str), Some(makeflags.as_str()));
        assert_eq!(env.get("CARGO_MAKEFLAGS").map(String::as_str), Some(makeflags.as_str()));

        let mut custom_env = BTreeMap::from([("MAKEFLAGS".to_string(), "-s".to_string())]);
        inject_jobserver_env(&mut custom_env, handle.jobserver().as_deref());
        let expected_merged = format!("-s {makeflags}");
        assert_eq!(custom_env.get("MAKEFLAGS").map(String::as_str), Some(expected_merged.as_str()));
        assert_eq!(custom_env.get("CARGO_MAKEFLAGS").map(String::as_str), Some(expected_merged.as_str()));

        // 3) Saturate the daemon's single global build slot and verify a build RPC queues cleanly instead
        //    of oversubscribing the host, then finishes once the held lease drops.
        let held_lease = handle
            .scheduler()
            .acquire(GlobalAdmissionRequest {
                client_id: "test:holder".to_string(),
                priority_class: OperatorPolicyClass::Ordinary,
                requested_cores: 1,
                requested_memory_bytes: 0,
                work_kind: WorkKind::Build,
            })
            .await
            .unwrap();
        assert_eq!(handle.scheduler_snapshot().active_jobs, 1);

        let sock_for_build = socket_path.clone();
        let build_task = tokio::spawn(async move {
            mantled_rpc_call(&sock_for_build, &MantledRequest::BuildWorkspace {
                workspace: ws_root,
                out_dir,
                trace_out: None,
                full_link: false,
                stamp_provenance: false,
            })
            .await
        });

        // Wait until the build RPC registers as a queued waiter on GlobalBuildScheduler.
        let mut saw_queued = false;
        for _ in 0..100 {
            let snap = handle.scheduler_snapshot();
            if snap.queued_waiters == 1 {
                assert_eq!(snap.active_jobs, 1, "active_jobs must not exceed max_jobs=1");
                saw_queued = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(saw_queued, "build RPC must queue on GlobalBuildScheduler when max_jobs is saturated");

        // Status RPC remains responsive while the build is queued and reports live counts.
        let mid_status = mantled_rpc_call(&socket_path, &MantledRequest::Status).await.unwrap();
        match mid_status {
            MantledResponse::Status { scheduler_snapshot, .. } => {
                assert_eq!(scheduler_snapshot.active_jobs, 1);
                assert_eq!(scheduler_snapshot.queued_waiters, 1);
            }
            other => panic!("expected Status response, got {other:?}"),
        }

        // Release the held lease -> queued build is admitted and succeeds.
        drop(held_lease);
        let build_resp = build_task.await.unwrap().unwrap();
        assert!(matches!(build_resp, MantledResponse::BuildWorkspace { .. }));

        let final_snap = handle.scheduler_snapshot();
        assert_eq!(final_snap.active_jobs, 0);
        assert_eq!(final_snap.queued_waiters, 0);
        assert_eq!(final_snap.total_admitted, 2);

        // 4) Shutdown cleanly unlinks the jobserver FIFO.
        handle.shutdown().await.unwrap();
        assert!(!fifo_path.exists(), "jobserver FIFO must be unlinked on daemon shutdown");
    }

    #[test]
    fn scheduler_env_config_parses_valid_values_and_defaults() {
        let empty = BTreeMap::new();
        let default_cfg = parse_scheduler_env_from_map(&empty, false).unwrap();
        assert_eq!(default_cfg.max_jobs, None);
        assert_eq!(default_cfg.jobserver_fifo_path, None);
        assert!(default_cfg.chunk_affinity_enabled);
        assert!(!default_cfg.chunk_affinity_explicit);

        let valid = BTreeMap::from([
            (ENV_GLOBAL_SCHEDULER_MAX_JOBS.to_string(), "8".to_string()),
            (ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO.to_string(), "/run/mantle-scheduler/jobserver.fifo".to_string()),
            (ENV_CHUNK_AFFINITY_ENABLED.to_string(), "0".to_string()),
        ]);
        let parsed = parse_scheduler_env_from_map(&valid, false).unwrap();
        assert_eq!(parsed.max_jobs, Some(8));
        assert_eq!(parsed.jobserver_fifo_path, Some(PathBuf::from("/run/mantle-scheduler/jobserver.fifo")));
        assert!(!parsed.chunk_affinity_enabled);
        assert!(parsed.chunk_affinity_explicit);

        for (raw, expected) in [
            ("1", true),
            ("true", true),
            ("TRUE", true),
            ("0", false),
            ("false", false),
        ] {
            let map = BTreeMap::from([(ENV_CHUNK_AFFINITY_ENABLED.to_string(), raw.to_string())]);
            let cfg = parse_scheduler_env_from_map(&map, false).unwrap();
            assert_eq!(cfg.chunk_affinity_enabled, expected, "raw={raw}");
            assert!(cfg.chunk_affinity_explicit);
        }
    }

    #[test]
    fn scheduler_env_config_rejects_invalid_values_fail_closed() {
        for bad_jobs in ["", "0", "-4", "abc", "999999"] {
            let map = BTreeMap::from([(ENV_GLOBAL_SCHEDULER_MAX_JOBS.to_string(), bad_jobs.to_string())]);
            assert!(
                parse_scheduler_env_from_map(&map, false).is_err(),
                "expected fail-closed rejection for max_jobs='{bad_jobs}'"
            );
        }

        for bad_fifo in [
            "",
            "relative/jobserver.fifo",
            "/tmp/mantle-scheduler/jobserver.fifo",
            "/var/run/mantle-scheduler/jobserver.fifo",
            "/run/jobserver.fifo",
            "/run/secrets/jobserver.fifo",
            "/run/mantle-scheduler/../escape/jobserver.fifo",
            "/run/mantle-scheduler/./jobserver.fifo",
            "/run//mantle-scheduler/jobserver.fifo",
            "/run/mantle-scheduler/job server.fifo",
            "/run/mantle-scheduler/'bad'.fifo",
            "/run/mantle-scheduler/",
        ] {
            let map = BTreeMap::from([(ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO.to_string(), bad_fifo.to_string())]);
            assert!(
                parse_scheduler_env_from_map(&map, false).is_err(),
                "expected fail-closed rejection for fifo='{bad_fifo}'"
            );
        }

        for bad_affinity in ["", "yes", "no", "2", "on", "off"] {
            let map = BTreeMap::from([(ENV_CHUNK_AFFINITY_ENABLED.to_string(), bad_affinity.to_string())]);
            assert!(
                parse_scheduler_env_from_map(&map, false).is_err(),
                "expected fail-closed rejection for chunk_affinity='{bad_affinity}'"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn mantled_daemon_wires_scheduler_env_custom_fifo_0660_and_chunk_affinity() {
        use crunch_build::chunk_affinity::ChunkTransferWeight;

        let tmp = tempfile::tempdir().unwrap();
        let socket_path = tmp.path().join("daemon/mantled.sock");
        let custom_fifo = tmp.path().join("mantle-scheduler/jobserver.fifo");

        // 1) Invalid custom FIFO path fails closed on daemon startup.
        let mut bad_cfg = MantledConfig::new(tmp.path().join("bad/mantled.sock"));
        bad_cfg.jobserver_fifo_path = Some(PathBuf::from("/run/mantle-scheduler/../escape.fifo"));
        assert!(start_mantled_daemon(bad_cfg).await.is_err());

        // 2) Valid SchedulerEnvConfig wires max_jobs, 0o660 shared FIFO, MAKEFLAGS, and
        //    chunk_affinity=false.
        let env_map = BTreeMap::from([
            (ENV_GLOBAL_SCHEDULER_MAX_JOBS.to_string(), "3".to_string()),
            (ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO.to_string(), custom_fifo.display().to_string()),
            (ENV_CHUNK_AFFINITY_ENABLED.to_string(), "false".to_string()),
        ]);
        let env_cfg = parse_scheduler_env_from_map(&env_map, true).unwrap();
        let mut cfg = MantledConfig::new(socket_path.clone());
        cfg.apply_scheduler_env(&env_cfg);

        let handle = start_mantled_daemon(cfg).await.unwrap();
        assert!(!handle.chunk_affinity_enabled());

        let expected_makeflags = format!("--jobserver-auth=fifo:{}", custom_fifo.display());
        let status = mantled_rpc_call(&socket_path, &MantledRequest::Status).await.unwrap();
        match status {
            MantledResponse::Status {
                scheduler_limits,
                jobserver_makeflags,
                jobserver_fifo_path,
                chunk_affinity_enabled,
                ..
            } => {
                assert_eq!(scheduler_limits.max_jobs, 3);
                assert_eq!(scheduler_limits.max_cores, 3);
                assert_eq!(jobserver_fifo_path.as_deref(), Some(custom_fifo.as_path()));
                assert_eq!(jobserver_makeflags.as_deref(), Some(expected_makeflags.as_str()));
                assert!(!chunk_affinity_enabled);
            }
            other => panic!("expected Status response, got {other:?}"),
        }

        assert!(custom_fifo.exists());
        let mode = fs::metadata(&custom_fifo).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660, "shared jobserver FIFO must be 0o660, got {mode:#o}");

        let child_env = handle.build_environment_map();
        assert_eq!(child_env.get("MAKEFLAGS").map(String::as_str), Some(expected_makeflags.as_str()));
        assert_eq!(child_env.get("CARGO_MAKEFLAGS").map(String::as_str), Some(expected_makeflags.as_str()));
        assert_eq!(child_env.get(ENV_GLOBAL_SCHEDULER_MAX_JOBS).map(String::as_str), Some("3"));
        assert_eq!(
            child_env.get(ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO).map(String::as_str),
            Some(custom_fifo.to_str().unwrap())
        );
        assert_eq!(child_env.get(ENV_CHUNK_AFFINITY_ENABLED).map(String::as_str), Some("0"));

        // 3) chunk_affinity_enabled=false bypasses remote chunk-affinity placement; true scores warm
        //    builder.
        let chunk_digest = [0xAB; 32];
        let demand = BuildPlacementDemand {
            goal_key: "goal:rust-lib".to_string(),
            required_features: BTreeSet::new(),
            input_chunks: vec![ChunkTransferWeight {
                digest: chunk_digest,
                compressed_bytes: 50 * 1024 * 1024,
            }],
            estimated_base_run_ms: 1_000,
            estimated_output_compressed_bytes: 1024 * 1024,
        };
        let builders = vec![
            RemoteBuilderProfile {
                builder_id: "cold-builder".to_string(),
                max_jobs: 8,
                active_jobs: 0,
                queued_jobs: 0,
                estimated_queue_wait_ms: 0,
                upload_bps: 10 * 1024 * 1024,
                download_bps: 100 * 1024 * 1024,
                speed_factor_milli: 1_000,
                supported_features: BTreeSet::new(),
                have_chunk_digests: BTreeSet::new(),
            },
            RemoteBuilderProfile {
                builder_id: "warm-builder".to_string(),
                max_jobs: 8,
                active_jobs: 0,
                queued_jobs: 0,
                estimated_queue_wait_ms: 0,
                upload_bps: 10 * 1024 * 1024,
                download_bps: 100 * 1024 * 1024,
                speed_factor_milli: 1_000,
                supported_features: BTreeSet::new(),
                have_chunk_digests: BTreeSet::from([chunk_digest]),
            },
        ];
        assert!(handle.score_remote_placement(&demand, &builders).unwrap().is_none());

        handle.shutdown().await.unwrap();
        assert!(!custom_fifo.exists(), "custom shared FIFO must unlink cleanly on shutdown");

        // Verify chunk_affinity_enabled=true selects the warm builder.
        let socket_path_on = tmp.path().join("daemon-on/mantled.sock");
        let fifo_on = tmp.path().join("mantle-scheduler-on/jobserver.fifo");
        let env_on = parse_scheduler_env_from_map(
            &BTreeMap::from([
                (ENV_GLOBAL_SCHEDULER_MAX_JOBS.to_string(), "4".to_string()),
                (ENV_GLOBAL_SCHEDULER_JOBSERVER_FIFO.to_string(), fifo_on.display().to_string()),
                (ENV_CHUNK_AFFINITY_ENABLED.to_string(), "1".to_string()),
            ]),
            true,
        )
        .unwrap();
        let mut cfg_on = MantledConfig::new(socket_path_on);
        cfg_on.apply_scheduler_env(&env_on);
        let handle_on = start_mantled_daemon(cfg_on).await.unwrap();
        assert!(handle_on.chunk_affinity_enabled());
        let decision = handle_on
            .score_remote_placement(&demand, &builders)
            .unwrap()
            .expect("chunk_affinity placement decision expected when enabled");
        assert_eq!(decision.selected_builder_id, "warm-builder");
        handle_on.shutdown().await.unwrap();
        assert!(!fifo_on.exists());
    }
}
