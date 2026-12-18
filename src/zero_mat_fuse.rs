//! Zero-materialization build outputs over FUSE 3 with BLAKE3/Bao-verified lazy faulting.
//!
//! A [`VirtualOutputManifest`] describes the files of a (remote) build output. Mounting it exposes
//! the complete nested directory tree immediately with **zero bytes fetched**: `ls`, `stat` and
//! `readdir` are answered from the manifest alone. Only the first kernel `read` of a regular file
//! faults that single file through a [`BaoSliceFetcher`], which must verify the bytes against the
//! manifest's BLAKE3 digest (fail-closed; the filesystem re-verifies defensively). Verified bytes
//! are cached in memory, so untouched sibling files never cost a single fetch.
//!
//! All mutating operations fail closed with `EROFS`; integrity failures surface as `EIO`.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::CStr;
use std::io;
use std::mem;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Duration;

use fuse_backend_rs::abi::fuse_abi::Attr;
use fuse_backend_rs::abi::fuse_abi::CreateIn;
use fuse_backend_rs::abi::fuse_abi::OpenOptions;
use fuse_backend_rs::abi::fuse_abi::SetattrValid;
use fuse_backend_rs::abi::fuse_abi::stat64;
use fuse_backend_rs::abi::fuse_abi::statvfs64;
use fuse_backend_rs::api::filesystem::Context;
use fuse_backend_rs::api::filesystem::DirEntry;
use fuse_backend_rs::api::filesystem::Entry;
use fuse_backend_rs::api::filesystem::FileSystem;
use fuse_backend_rs::api::filesystem::FsOptions;
use fuse_backend_rs::api::filesystem::ZeroCopyReader;
use fuse_backend_rs::api::filesystem::ZeroCopyWriter;
use fuse_backend_rs::api::server::Server;
use fuse_backend_rs::transport::FuseChannel;
use fuse_backend_rs::transport::FuseSession;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

/// Schema identifier of [`VirtualOutputManifest`].
pub const VIRTUAL_OUTPUT_SCHEMA_V1: &str = "mantle.virtual-output.v1";

/// Root directory inode number for [`ZeroMatFuseFs`].
pub const ZERO_MAT_ROOT_INODE: u64 = 1;

/// FUSE filesystem name shown in `/proc/mounts`.
const FUSE_FS_NAME: &str = "mantle-zeromat";

/// Canonical deterministic timestamp (seconds since Unix epoch).
const ZERO_MAT_MTIME_SECS: u64 = 1;

/// Logical block size reported in `getattr` / `statfs`.
const FUSE_BLKSIZE: u32 = 4096;

/// `st_blocks` unit size (512-byte sectors).
const STAT_SECTOR_BYTES: u64 = 512;

/// Maximum POSIX filename component length in bytes.
const MAX_COMPONENT_BYTES: usize = 255;

/// Maximum number of manifest entries accepted.
const MAX_MANIFEST_ENTRIES: usize = 1_000_000;

/// Maximum size of a single faulted file (4 GiB), bounding in-memory caching.
const MAX_FAULT_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Canonical length of a lowercase hex BLAKE3 digest.
const BLAKE3_HEX_LEN: usize = 64;

/// One file of a virtual build output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualOutputEntry {
    /// Relative path inside the output, `/`-separated (e.g. `bin/app`).
    pub rel_path: String,
    /// Exact file size in bytes.
    pub size_bytes: u64,
    /// POSIX permission bits (write bits are masked: the mount is read-only).
    pub mode: u32,
    /// Lowercase hex BLAKE3 digest of the full file contents.
    pub blake3_hex: String,
    /// Optional Iroh `BlobTicket` from which the verified bytes can be pulled.
    pub blob_ticket: Option<String>,
}

/// Manifest describing a virtual (not materialized) build output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualOutputManifest {
    /// Must equal [`VIRTUAL_OUTPUT_SCHEMA_V1`].
    pub schema: String,
    /// Digest of the action that produced the output.
    pub action_digest: String,
    /// Files of the output.
    pub entries: Vec<VirtualOutputEntry>,
}

/// Lazy, verifying source of file contents.
pub trait BaoSliceFetcher: Send + Sync {
    /// Fetch the complete file for `entry`, verifying that its BLAKE3 digest equals
    /// `entry.blake3_hex` **before** returning any byte (fail-closed).
    fn fetch_verified_file(&self, entry: &VirtualOutputEntry) -> Result<Vec<u8>, RunError>;
}

fn blake3_hex_of(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn is_canonical_blake3_hex(value: &str) -> bool {
    value.len() == BLAKE3_HEX_LEN && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn verify_entry_bytes(entry: &VirtualOutputEntry, bytes: &[u8]) -> Result<(), RunError> {
    let actual = blake3_hex_of(bytes);
    if actual != entry.blake3_hex {
        return Err(RunError::Build(format!(
            "integrity failure for '{}': expected blake3 {}, computed {actual}",
            entry.rel_path, entry.blake3_hex
        )));
    }
    if bytes.len() as u64 != entry.size_bytes {
        return Err(RunError::Build(format!(
            "integrity failure for '{}': expected {} bytes, got {}",
            entry.rel_path,
            entry.size_bytes,
            bytes.len()
        )));
    }
    Ok(())
}

/// In-memory blob store keyed by BLAKE3 hex; deterministic fetcher for tests and local caches.
#[derive(Debug, Default)]
pub struct MemoryBaoFetcher {
    blobs: Mutex<BTreeMap<String, Vec<u8>>>,
    fetches: AtomicU64,
}

impl MemoryBaoFetcher {
    /// Create an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Store `bytes` under their true BLAKE3 digest and return that digest.
    pub fn insert(&self, bytes: Vec<u8>) -> String {
        let hex = blake3_hex_of(&bytes);
        self.insert_unchecked(hex.clone(), bytes);
        hex
    }

    /// Store `bytes` under an arbitrary key (used to simulate tampered or poisoned blobs).
    pub fn insert_unchecked(&self, blake3_hex: String, bytes: Vec<u8>) {
        self.blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(blake3_hex, bytes);
    }

    /// Number of fetch calls served (successful or not).
    #[must_use]
    pub fn fetch_count(&self) -> u64 {
        self.fetches.load(Ordering::SeqCst)
    }
}

impl BaoSliceFetcher for MemoryBaoFetcher {
    fn fetch_verified_file(&self, entry: &VirtualOutputEntry) -> Result<Vec<u8>, RunError> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        let bytes = self
            .blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&entry.blake3_hex)
            .cloned()
            .ok_or_else(|| {
                RunError::Build(format!(
                    "blob {} for '{}' not found in memory store",
                    entry.blake3_hex, entry.rel_path
                ))
            })?;
        verify_entry_bytes(entry, &bytes)?;
        Ok(bytes)
    }
}

/// Fetcher that pulls Bao-verified blobs from Iroh peers via `entry.blob_ticket` on first fault.
///
/// Each blob is pulled once into `<cache_dir>/<blake3_hex>.blob`; later faults re-verify and reuse
/// the cache file. Must be called from a non-async thread (FUSE worker threads qualify).
pub struct IrohTicketBaoFetcher {
    cache_dir: PathBuf,
    relay_enabled: bool,
    loopback_only: bool,
    timeout: Duration,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    pulls: AtomicU64,
}

impl std::fmt::Debug for IrohTicketBaoFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrohTicketBaoFetcher")
            .field("cache_dir", &self.cache_dir)
            .field("relay_enabled", &self.relay_enabled)
            .field("loopback_only", &self.loopback_only)
            .finish_non_exhaustive()
    }
}

impl IrohTicketBaoFetcher {
    /// Create a fetcher with default (relay-enabled, non-loopback, 60 s) transport options.
    pub fn new(cache_dir: PathBuf) -> Result<Self, RunError> {
        Self::with_options(cache_dir, true, false, Duration::from_secs(60))
    }

    /// Create a fetcher with explicit relay / loopback / timeout controls.
    pub fn with_options(
        cache_dir: PathBuf,
        relay_enabled: bool,
        loopback_only: bool,
        timeout: Duration,
    ) -> Result<Self, RunError> {
        std::fs::create_dir_all(&cache_dir).map_err(|err| {
            RunError::Internal(format!("creating zero-mat blob cache '{}': {err}", cache_dir.display()))
        })?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("mantle-zeromat-iroh")
            .build()
            .map_err(|err| RunError::Internal(format!("building iroh fetch runtime: {err}")))?;
        Ok(Self {
            cache_dir,
            relay_enabled,
            loopback_only,
            timeout,
            runtime: Mutex::new(Some(runtime)),
            pulls: AtomicU64::new(0),
        })
    }

    /// Number of network pulls performed (cache hits excluded).
    #[must_use]
    pub fn pull_count(&self) -> u64 {
        self.pulls.load(Ordering::SeqCst)
    }

    fn cache_path(&self, entry: &VirtualOutputEntry) -> Result<PathBuf, RunError> {
        if !is_canonical_blake3_hex(&entry.blake3_hex) {
            return Err(RunError::Build(format!(
                "entry '{}' has non-canonical blake3 digest",
                entry.rel_path
            )));
        }
        Ok(self.cache_dir.join(format!("{}.blob", entry.blake3_hex)))
    }
}

impl Drop for IrohTicketBaoFetcher {
    fn drop(&mut self) {
        let runtime = self.runtime.get_mut().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(runtime) = runtime {
            runtime.shutdown_background();
        }
    }
}

impl BaoSliceFetcher for IrohTicketBaoFetcher {
    fn fetch_verified_file(&self, entry: &VirtualOutputEntry) -> Result<Vec<u8>, RunError> {
        let cache_path = self.cache_path(entry)?;
        if let Ok(cached) = std::fs::read(&cache_path) {
            if verify_entry_bytes(entry, &cached).is_ok() {
                return Ok(cached);
            }
            // Corrupt cache file: discard and re-pull.
            let _ = std::fs::remove_file(&cache_path);
        }
        let ticket = entry.blob_ticket.as_deref().ok_or_else(|| {
            RunError::Build(format!("entry '{}' has no blob_ticket to fault from", entry.rel_path))
        })?;
        let handle = {
            let guard = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
            guard
                .as_ref()
                .ok_or_else(|| RunError::Internal("iroh fetch runtime already shut down".to_string()))?
                .handle()
                .clone()
        };
        self.pulls.fetch_add(1, Ordering::SeqCst);
        let report = handle
            .block_on(mantle_iroh_mesh::pull_blob_ticket_to_file_with_options(
                ticket,
                &cache_path,
                self.relay_enabled,
                self.loopback_only,
                self.timeout,
            ))
            .map_err(|err| RunError::Build(format!("pulling '{}' over iroh: {err}", entry.rel_path)))?;
        if report.hash_hex != entry.blake3_hex {
            let _ = std::fs::remove_file(&cache_path);
            return Err(RunError::Build(format!(
                "integrity failure for '{}': ticket delivered blake3 {} but manifest expects {}",
                entry.rel_path, report.hash_hex, entry.blake3_hex
            )));
        }
        let bytes = std::fs::read(&cache_path)
            .map_err(|err| RunError::Internal(format!("reading cached blob '{}': {err}", cache_path.display())))?;
        if let Err(err) = verify_entry_bytes(entry, &bytes) {
            let _ = std::fs::remove_file(&cache_path);
            return Err(err);
        }
        Ok(bytes)
    }
}

/// Snapshot of zero-materialization counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ZeroMatMetrics {
    /// Regular files visible in the mount.
    pub files_exposed: u64,
    /// Files faulted (fetched and verified) so far.
    pub files_faulted: u64,
    /// Total verified bytes faulted so far.
    pub bytes_faulted: u64,
    /// Reads served from the in-memory cache of an already faulted file.
    pub cache_hits: u64,
    /// Faults rejected because fetching or BLAKE3 verification failed.
    pub integrity_failures: u64,
}

#[derive(Debug, Default)]
struct AtomicMetrics {
    files_faulted: AtomicU64,
    bytes_faulted: AtomicU64,
    cache_hits: AtomicU64,
    integrity_failures: AtomicU64,
}

fn os_err(code: libc::c_int) -> io::Error {
    io::Error::from_raw_os_error(code)
}

enum NodeKind {
    Dir {
        children: BTreeMap<String, u64>,
    },
    File {
        entry: VirtualOutputEntry,
        data: Mutex<Option<Arc<Vec<u8>>>>,
    },
}

struct Node {
    ino: u64,
    kind: NodeKind,
}

/// Validate a manifest relative path and split it into components.
fn split_rel_path(rel_path: &str) -> Result<Vec<&str>, RunError> {
    let bad = |why: &str| RunError::Build(format!("invalid manifest rel_path '{rel_path}': {why}"));
    if rel_path.is_empty() {
        return Err(bad("empty"));
    }
    let components: Vec<&str> = rel_path.split('/').collect();
    for component in &components {
        if component.is_empty() {
            return Err(bad("empty component (leading, trailing or doubled '/')"));
        }
        if *component == "." || *component == ".." {
            return Err(bad("'.' and '..' components are forbidden"));
        }
        if component.contains('\0') {
            return Err(bad("NUL byte"));
        }
        if component.len() > MAX_COMPONENT_BYTES {
            return Err(bad("component exceeds 255 bytes"));
        }
    }
    Ok(components)
}

/// Read-only FUSE 3 filesystem lazily exposing a [`VirtualOutputManifest`].
pub struct ZeroMatFuseFs {
    nodes: Vec<Node>,
    fetcher: Arc<dyn BaoSliceFetcher>,
    metrics: AtomicMetrics,
    files_exposed: u64,
    action_digest: String,
}

impl std::fmt::Debug for ZeroMatFuseFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZeroMatFuseFs")
            .field("action_digest", &self.action_digest)
            .field("nodes", &self.nodes.len())
            .field("files_exposed", &self.files_exposed)
            .finish_non_exhaustive()
    }
}

impl ZeroMatFuseFs {
    /// Build the full nested directory hierarchy from `manifest` without fetching any byte.
    pub fn new(manifest: VirtualOutputManifest, fetcher: Arc<dyn BaoSliceFetcher>) -> Result<Self, RunError> {
        if manifest.schema != VIRTUAL_OUTPUT_SCHEMA_V1 {
            return Err(RunError::Build(format!(
                "unsupported virtual output schema '{}' (expected '{VIRTUAL_OUTPUT_SCHEMA_V1}')",
                manifest.schema
            )));
        }
        if manifest.entries.len() > MAX_MANIFEST_ENTRIES {
            return Err(RunError::Build(format!(
                "virtual output manifest has {} entries, exceeding limit {MAX_MANIFEST_ENTRIES}",
                manifest.entries.len()
            )));
        }
        let mut nodes = vec![Node {
            ino: ZERO_MAT_ROOT_INODE,
            kind: NodeKind::Dir {
                children: BTreeMap::new(),
            },
        }];
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut files_exposed = 0u64;
        for entry in &manifest.entries {
            if !seen.insert(entry.rel_path.as_str()) {
                return Err(RunError::Build(format!("duplicate manifest rel_path '{}'", entry.rel_path)));
            }
            if !is_canonical_blake3_hex(&entry.blake3_hex) {
                return Err(RunError::Build(format!(
                    "entry '{}' has non-canonical blake3 digest '{}'",
                    entry.rel_path, entry.blake3_hex
                )));
            }
            if entry.size_bytes > MAX_FAULT_FILE_BYTES {
                return Err(RunError::Build(format!(
                    "entry '{}' ({} bytes) exceeds per-file limit {MAX_FAULT_FILE_BYTES}",
                    entry.rel_path, entry.size_bytes
                )));
            }
            let components = split_rel_path(&entry.rel_path)?;
            let (file_name, dirs) = components
                .split_last()
                .ok_or_else(|| RunError::Build(format!("invalid manifest rel_path '{}'", entry.rel_path)))?;
            let mut parent_idx = 0usize;
            for dir in dirs {
                let existing = match &nodes[parent_idx].kind {
                    NodeKind::Dir { children } => children.get(*dir).copied(),
                    NodeKind::File { .. } => None,
                };
                parent_idx = if let Some(ino) = existing {
                    let idx = (ino - 1) as usize;
                    if matches!(nodes[idx].kind, NodeKind::File { .. }) {
                        return Err(RunError::Build(format!(
                            "manifest path '{}' uses file '{dir}' as a directory",
                            entry.rel_path
                        )));
                    }
                    idx
                } else {
                    let ino = nodes.len() as u64 + 1;
                    nodes.push(Node {
                        ino,
                        kind: NodeKind::Dir {
                            children: BTreeMap::new(),
                        },
                    });
                    if let NodeKind::Dir { children } = &mut nodes[parent_idx].kind {
                        children.insert((*dir).to_string(), ino);
                    }
                    (ino - 1) as usize
                };
            }
            let ino = nodes.len() as u64 + 1;
            if let NodeKind::Dir { children } = &mut nodes[parent_idx].kind {
                if children.contains_key(*file_name) {
                    return Err(RunError::Build(format!(
                        "manifest path '{}' collides with an existing directory",
                        entry.rel_path
                    )));
                }
                children.insert((*file_name).to_string(), ino);
            }
            nodes.push(Node {
                ino,
                kind: NodeKind::File {
                    entry: entry.clone(),
                    data: Mutex::new(None),
                },
            });
            files_exposed += 1;
        }
        Ok(Self {
            nodes,
            fetcher,
            metrics: AtomicMetrics::default(),
            files_exposed,
            action_digest: manifest.action_digest,
        })
    }

    /// Current counters.
    #[must_use]
    pub fn metrics(&self) -> ZeroMatMetrics {
        ZeroMatMetrics {
            files_exposed: self.files_exposed,
            files_faulted: self.metrics.files_faulted.load(Ordering::SeqCst),
            bytes_faulted: self.metrics.bytes_faulted.load(Ordering::SeqCst),
            cache_hits: self.metrics.cache_hits.load(Ordering::SeqCst),
            integrity_failures: self.metrics.integrity_failures.load(Ordering::SeqCst),
        }
    }

    fn node(&self, inode: u64) -> Option<&Node> {
        let idx = usize::try_from(inode.checked_sub(1)?).ok()?;
        self.nodes.get(idx)
    }

    fn dir_children(&self, inode: u64) -> io::Result<&BTreeMap<String, u64>> {
        match &self.node(inode).ok_or_else(|| os_err(libc::ENOENT))?.kind {
            NodeKind::Dir { children } => Ok(children),
            NodeKind::File { .. } => Err(os_err(libc::ENOTDIR)),
        }
    }

    fn attr_of(node: &Node) -> Attr {
        let (size, mode, nlink) = match &node.kind {
            NodeKind::Dir { .. } => (0, libc::S_IFDIR | 0o555, 2),
            NodeKind::File { entry, .. } => {
                let perms = (entry.mode & 0o555) | 0o400;
                (entry.size_bytes, libc::S_IFREG | perms, 1)
            }
        };
        Attr {
            ino: node.ino,
            size,
            blocks: size.div_ceil(STAT_SECTOR_BYTES),
            atime: ZERO_MAT_MTIME_SECS,
            mtime: ZERO_MAT_MTIME_SECS,
            ctime: ZERO_MAT_MTIME_SECS,
            atimensec: 0,
            mtimensec: 0,
            ctimensec: 0,
            mode,
            nlink,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: FUSE_BLKSIZE,
            flags: 0,
        }
    }

    fn entry_of(node: &Node) -> Entry {
        Entry {
            inode: node.ino,
            generation: 0,
            attr: Self::attr_of(node).into(),
            attr_flags: 0,
            attr_timeout: Duration::MAX,
            entry_timeout: Duration::MAX,
        }
    }

    fn dirent_type(node: &Node) -> u32 {
        match node.kind {
            NodeKind::Dir { .. } => u32::from(libc::DT_DIR),
            NodeKind::File { .. } => u32::from(libc::DT_REG),
        }
    }

    /// Fault `entry` through the fetcher exactly once (concurrent readers serialize per file).
    fn faulted_bytes(&self, entry: &VirtualOutputEntry, slot: &Mutex<Option<Arc<Vec<u8>>>>) -> io::Result<Arc<Vec<u8>>> {
        let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(bytes) = guard.as_ref() {
            self.metrics.cache_hits.fetch_add(1, Ordering::SeqCst);
            return Ok(Arc::clone(bytes));
        }
        let fetched = self
            .fetcher
            .fetch_verified_file(entry)
            .and_then(|bytes| verify_entry_bytes(entry, &bytes).map(|()| bytes));
        match fetched {
            Ok(bytes) => {
                self.metrics.files_faulted.fetch_add(1, Ordering::SeqCst);
                self.metrics
                    .bytes_faulted
                    .fetch_add(bytes.len() as u64, Ordering::SeqCst);
                let bytes = Arc::new(bytes);
                *guard = Some(Arc::clone(&bytes));
                Ok(bytes)
            }
            Err(err) => {
                self.metrics.integrity_failures.fetch_add(1, Ordering::SeqCst);
                tracing::error!(
                    action = %self.action_digest,
                    path = %entry.rel_path,
                    error = %err.message(),
                    "zero-materialization fault rejected (fail-closed)"
                );
                Err(os_err(libc::EIO))
            }
        }
    }
}

impl FileSystem for ZeroMatFuseFs {
    type Inode = u64;
    type Handle = u64;

    fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
        let wanted =
            FsOptions::ASYNC_READ | FsOptions::DO_READDIRPLUS | FsOptions::READDIRPLUS_AUTO | FsOptions::PARALLEL_DIROPS;
        Ok(wanted & capable)
    }

    fn lookup(&self, _ctx: &Context, parent: Self::Inode, name: &CStr) -> io::Result<Entry> {
        let children = self.dir_children(parent)?;
        let Ok(name_str) = name.to_str() else {
            return Err(os_err(libc::ENOENT));
        };
        let ino = children.get(name_str).ok_or_else(|| os_err(libc::ENOENT))?;
        let node = self.node(*ino).ok_or_else(|| os_err(libc::ENOENT))?;
        Ok(Self::entry_of(node))
    }

    fn getattr(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Option<Self::Handle>,
    ) -> io::Result<(stat64, Duration)> {
        let node = self.node(inode).ok_or_else(|| os_err(libc::ENOENT))?;
        Ok((Self::attr_of(node).into(), Duration::MAX))
    }

    fn opendir(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _flags: u32,
    ) -> io::Result<(Option<Self::Handle>, OpenOptions)> {
        self.dir_children(inode)?;
        Ok((None, OpenOptions::KEEP_CACHE | OpenOptions::CACHE_DIR))
    }

    fn readdir(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Self::Handle,
        _size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry) -> io::Result<usize>,
    ) -> io::Result<()> {
        let children = self.dir_children(inode)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (idx, (name, ino)) in children.iter().enumerate().skip(start) {
            let node = self.node(*ino).ok_or_else(|| os_err(libc::EIO))?;
            let written = add_entry(DirEntry {
                ino: *ino,
                offset: (idx as u64).saturating_add(1),
                type_: Self::dirent_type(node),
                name: name.as_bytes(),
            })?;
            if written == 0 {
                break;
            }
        }
        Ok(())
    }

    fn readdirplus(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Self::Handle,
        _size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry, Entry) -> io::Result<usize>,
    ) -> io::Result<()> {
        let children = self.dir_children(inode)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (idx, (name, ino)) in children.iter().enumerate().skip(start) {
            let node = self.node(*ino).ok_or_else(|| os_err(libc::EIO))?;
            let written = add_entry(
                DirEntry {
                    ino: *ino,
                    offset: (idx as u64).saturating_add(1),
                    type_: Self::dirent_type(node),
                    name: name.as_bytes(),
                },
                Self::entry_of(node),
            )?;
            if written == 0 {
                break;
            }
        }
        Ok(())
    }

    fn releasedir(&self, _ctx: &Context, _inode: Self::Inode, _flags: u32, _handle: Self::Handle) -> io::Result<()> {
        Ok(())
    }

    fn open(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        flags: u32,
        _fuse_flags: u32,
    ) -> io::Result<(Option<Self::Handle>, OpenOptions, Option<u32>)> {
        let accmode = (flags as libc::c_int) & libc::O_ACCMODE;
        if accmode == libc::O_WRONLY
            || accmode == libc::O_RDWR
            || ((flags as libc::c_int) & (libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND)) != 0
        {
            return Err(os_err(libc::EROFS));
        }
        match &self.node(inode).ok_or_else(|| os_err(libc::ENOENT))?.kind {
            NodeKind::Dir { .. } => Err(os_err(libc::EISDIR)),
            NodeKind::File { .. } => Ok((None, OpenOptions::KEEP_CACHE, None)),
        }
    }

    fn read(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Self::Handle,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
        _lock_owner: Option<u64>,
        _flags: u32,
    ) -> io::Result<usize> {
        let node = self.node(inode).ok_or_else(|| os_err(libc::ENOENT))?;
        let NodeKind::File { entry, data } = &node.kind else {
            return Err(os_err(libc::EISDIR));
        };
        let bytes = self.faulted_bytes(entry, data)?;
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= bytes.len() {
            return Ok(0);
        }
        let end = start.saturating_add(size as usize).min(bytes.len());
        let slice = &bytes[start..end];
        w.write_all(slice)?;
        Ok(slice.len())
    }

    fn release(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _flags: u32,
        _handle: Self::Handle,
        _flush: bool,
        _flock_release: bool,
        _lock_owner: Option<u64>,
    ) -> io::Result<()> {
        Ok(())
    }

    fn statfs(&self, _ctx: &Context, _inode: Self::Inode) -> io::Result<statvfs64> {
        // SAFETY: `statvfs64` is a plain C struct with only POD integer fields.
        let mut st: statvfs64 = unsafe { mem::zeroed() };
        let blk = u64::from(FUSE_BLKSIZE);
        st.f_bsize = blk;
        st.f_frsize = blk;
        st.f_files = self.nodes.len() as u64;
        st.f_flag = libc::ST_RDONLY;
        st.f_namemax = MAX_COMPONENT_BYTES as u64;
        Ok(st)
    }

    fn setattr(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _attr: stat64,
        _handle: Option<Self::Handle>,
        _valid: SetattrValid,
    ) -> io::Result<(stat64, Duration)> {
        Err(os_err(libc::EROFS))
    }

    fn symlink(&self, _ctx: &Context, _linkname: &CStr, _parent: Self::Inode, _name: &CStr) -> io::Result<Entry> {
        Err(os_err(libc::EROFS))
    }

    fn mknod(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _name: &CStr,
        _mode: u32,
        _rdev: u32,
        _umask: u32,
    ) -> io::Result<Entry> {
        Err(os_err(libc::EROFS))
    }

    fn mkdir(&self, _ctx: &Context, _parent: Self::Inode, _name: &CStr, _mode: u32, _umask: u32) -> io::Result<Entry> {
        Err(os_err(libc::EROFS))
    }

    fn unlink(&self, _ctx: &Context, _parent: Self::Inode, _name: &CStr) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }

    fn rmdir(&self, _ctx: &Context, _parent: Self::Inode, _name: &CStr) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }

    fn rename(
        &self,
        _ctx: &Context,
        _olddir: Self::Inode,
        _oldname: &CStr,
        _newdir: Self::Inode,
        _newname: &CStr,
        _flags: u32,
    ) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }

    fn link(&self, _ctx: &Context, _inode: Self::Inode, _newparent: Self::Inode, _newname: &CStr) -> io::Result<Entry> {
        Err(os_err(libc::EROFS))
    }

    fn create(
        &self,
        _ctx: &Context,
        _parent: Self::Inode,
        _name: &CStr,
        _args: CreateIn,
    ) -> io::Result<(Entry, Option<Self::Handle>, OpenOptions, Option<u32>)> {
        Err(os_err(libc::EROFS))
    }

    fn write(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _handle: Self::Handle,
        _r: &mut dyn ZeroCopyReader,
        _size: u32,
        _offset: u64,
        _lock_owner: Option<u64>,
        _delayed_write: bool,
        _flags: u32,
        _fuse_flags: u32,
    ) -> io::Result<usize> {
        Err(os_err(libc::EROFS))
    }

    fn fallocate(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _handle: Self::Handle,
        _mode: u32,
        _offset: u64,
        _length: u64,
    ) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }

    fn setxattr(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _name: &CStr,
        _value: &[u8],
        _flags: u32,
    ) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }

    fn removexattr(&self, _ctx: &Context, _inode: Self::Inode, _name: &CStr) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }
}

/// Active FUSE 3 mount of a [`ZeroMatFuseFs`].
///
/// Unmounts cleanly and joins all worker threads on [`Self::unmount`] or [`Drop`].
pub struct ZeroMatMountHandle {
    mountpoint: PathBuf,
    fs: Arc<ZeroMatFuseFs>,
    session: Mutex<Option<FuseSession>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for ZeroMatMountHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZeroMatMountHandle")
            .field("mountpoint", &self.mountpoint)
            .field("metrics", &self.fs.metrics())
            .finish_non_exhaustive()
    }
}

impl ZeroMatMountHandle {
    /// Canonical path where the virtual output is mounted.
    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    /// Current zero-materialization counters.
    pub fn metrics(&self) -> ZeroMatMetrics {
        self.fs.metrics()
    }

    /// Unmount the FUSE filesystem, wake any waiting worker threads, and join them.
    pub fn unmount(self) -> Result<(), RunError> {
        self.unmount_inner()
    }

    fn unmount_inner(&self) -> Result<(), RunError> {
        let maybe_session = self.session.lock().unwrap_or_else(PoisonError::into_inner).take();
        let mut first_err: Option<RunError> = None;
        if let Some(mut session) = maybe_session {
            if let Err(err) = session.umount() {
                first_err = Some(RunError::Internal(format!(
                    "unmounting zero-mat FUSE at {}: {err}",
                    self.mountpoint.display()
                )));
            }
            if let Err(err) = session.wake()
                && first_err.is_none()
            {
                first_err = Some(RunError::Internal(format!(
                    "waking zero-mat FUSE workers at {}: {err}",
                    self.mountpoint.display()
                )));
            }
            drop(session);
        }
        let workers = mem::take(&mut *self.workers.lock().unwrap_or_else(PoisonError::into_inner));
        for worker in workers {
            let _ = worker.join();
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl Drop for ZeroMatMountHandle {
    fn drop(&mut self) {
        if let Err(err) = self.unmount_inner() {
            tracing::error!(
                mountpoint = %self.mountpoint.display(),
                error = %err.message(),
                "failed to unmount zero-mat FUSE on drop"
            );
        }
    }
}

fn serve_fuse_channel(server: Arc<Server<Arc<ZeroMatFuseFs>>>, mut channel: FuseChannel) {
    loop {
        match channel.get_request() {
            Ok(Some((reader, writer))) => {
                if let Err(err) = server.handle_message(reader, writer.into(), None, None) {
                    match err {
                        fuse_backend_rs::Error::EncodeMessage(io_err)
                            if matches!(io_err.raw_os_error(), Some(libc::EBADFD | libc::ENODEV)) =>
                        {
                            break;
                        }
                        other => {
                            tracing::warn!(error = ?other, "zero-mat FUSE request handler error");
                        }
                    }
                }
            }
            Ok(None) => break,
            Err(err) => {
                tracing::debug!(error = ?err, "zero-mat FUSE channel stopped");
                break;
            }
        }
    }
}

/// Mount `manifest` at `mountpoint` as a read-only, lazily faulting FUSE 3 filesystem.
///
/// Spawns `num_threads.max(1)` worker threads. Mounting, `ls`, `stat` and `readdir` fetch zero
/// bytes; the first `read` of each file faults it through `fetcher`.
pub fn mount_zero_mat_fuse(
    manifest: VirtualOutputManifest,
    fetcher: Arc<dyn BaoSliceFetcher>,
    mountpoint: &Path,
    num_threads: usize,
) -> Result<ZeroMatMountHandle, RunError> {
    let thread_count = num_threads.max(1);
    let fs = Arc::new(ZeroMatFuseFs::new(manifest, fetcher)?);
    let server = Arc::new(Server::new(Arc::clone(&fs)));

    let mut session = FuseSession::new(mountpoint, FUSE_FS_NAME, "", true).map_err(|err| {
        RunError::Internal(format!(
            "initializing zero-mat FUSE session at {}: {err}",
            mountpoint.display()
        ))
    })?;
    session.set_allow_other(false);
    session.mount().map_err(|err| {
        RunError::Internal(format!("mounting zero-mat FUSE at {}: {err}", mountpoint.display()))
    })?;
    let canonical_mountpoint = session.mountpoint().to_path_buf();

    let mut workers: Vec<JoinHandle<()>> = Vec::with_capacity(thread_count);
    for idx in 0..thread_count {
        let failure = match session.new_channel() {
            Ok(channel) => {
                let server_clone = Arc::clone(&server);
                match std::thread::Builder::new()
                    .name(format!("mantle-zeromat-fuse-{idx}"))
                    .spawn(move || serve_fuse_channel(server_clone, channel))
                {
                    Ok(handle) => {
                        workers.push(handle);
                        None
                    }
                    Err(err) => Some(format!("spawning zero-mat FUSE worker #{idx}: {err}")),
                }
            }
            Err(err) => Some(format!(
                "creating zero-mat FUSE channel #{idx} at {}: {err}",
                canonical_mountpoint.display()
            )),
        };
        if let Some(message) = failure {
            let _ = session.umount();
            let _ = session.wake();
            drop(session);
            for worker in workers {
                let _ = worker.join();
            }
            return Err(RunError::Internal(message));
        }
    }

    Ok(ZeroMatMountHandle {
        mountpoint: canonical_mountpoint,
        fs,
        session: Mutex::new(Some(session)),
        workers: Mutex::new(workers),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use tempfile::TempDir;

    use super::*;

    const HELLO: &[u8] = b"#!/bin/sh\necho hello from a virtual build output\n";

    fn entry(rel: &str, bytes: &[u8], mode: u32) -> VirtualOutputEntry {
        VirtualOutputEntry {
            rel_path: rel.to_string(),
            size_bytes: bytes.len() as u64,
            mode,
            blake3_hex: blake3_hex_of(bytes),
            blob_ticket: None,
        }
    }

    fn manifest(entries: Vec<VirtualOutputEntry>) -> VirtualOutputManifest {
        VirtualOutputManifest {
            schema: VIRTUAL_OUTPUT_SCHEMA_V1.to_string(),
            action_digest: "sha256:test-action".to_string(),
            entries,
        }
    }

    fn big_payload() -> Vec<u8> {
        (0..(512 * 1024)).map(|i| (i % 253) as u8).collect()
    }

    #[test]
    fn manifest_serde_roundtrip_and_schema_check() {
        let m = manifest(vec![entry("bin/hello", HELLO, 0o755)]);
        let json = serde_json::to_string(&m).expect("serialize");
        assert_eq!(serde_json::from_str::<VirtualOutputManifest>(&json).expect("de"), m);
        let mut bad = m;
        bad.schema = "other".to_string();
        let err = ZeroMatFuseFs::new(bad, Arc::new(MemoryBaoFetcher::new())).expect_err("schema");
        assert!(err.message().contains("unsupported virtual output schema"));
    }

    #[test]
    fn manifest_rejects_hostile_paths_and_conflicts() {
        let fetcher = Arc::new(MemoryBaoFetcher::new());
        for bad in ["", "/abs", "a//b", "a/../b", "./a", "a/", "nul\0byte"] {
            let m = manifest(vec![entry(bad, b"x", 0o644)]);
            assert!(
                ZeroMatFuseFs::new(m, fetcher.clone()).is_err(),
                "path {bad:?} must be rejected"
            );
        }
        let dup = manifest(vec![entry("a", b"x", 0o644), entry("a", b"x", 0o644)]);
        assert!(ZeroMatFuseFs::new(dup, fetcher.clone()).is_err());
        let file_as_dir = manifest(vec![entry("a", b"x", 0o644), entry("a/b", b"y", 0o644)]);
        assert!(ZeroMatFuseFs::new(file_as_dir, fetcher.clone()).is_err());
        let dir_as_file = manifest(vec![entry("a/b", b"y", 0o644), entry("a", b"x", 0o644)]);
        assert!(ZeroMatFuseFs::new(dir_as_file, fetcher.clone()).is_err());
        let mut bad_hash = entry("a", b"x", 0o644);
        bad_hash.blake3_hex = "ABC".to_string();
        assert!(ZeroMatFuseFs::new(manifest(vec![bad_hash]), fetcher).is_err());
    }

    #[test]
    fn memory_fetcher_fails_closed_on_tampered_blob() {
        let fetcher = MemoryBaoFetcher::new();
        let e = entry("bin/hello", HELLO, 0o755);
        fetcher.insert_unchecked(e.blake3_hex.clone(), b"TAMPERED CONTENT".to_vec());
        let err = fetcher.fetch_verified_file(&e).expect_err("tampered");
        assert!(err.message().contains("integrity failure"), "{}", err.message());
        fetcher.insert(HELLO.to_vec());
        assert_eq!(fetcher.fetch_verified_file(&e).expect("clean"), HELLO);
        let missing = entry("nope", b"nope", 0o644);
        assert!(fetcher.fetch_verified_file(&missing).is_err());
    }

    #[test]
    fn fs_reverifies_even_when_fetcher_lies() {
        struct LyingFetcher;
        impl BaoSliceFetcher for LyingFetcher {
            fn fetch_verified_file(&self, _entry: &VirtualOutputEntry) -> Result<Vec<u8>, RunError> {
                Ok(b"unverified garbage".to_vec())
            }
        }
        let e = entry("bin/hello", HELLO, 0o755);
        let fs = ZeroMatFuseFs::new(manifest(vec![e.clone()]), Arc::new(LyingFetcher)).expect("fs");
        let NodeKind::File { entry, data } = &fs.nodes[2].kind else {
            panic!("expected file node");
        };
        let err = fs.faulted_bytes(entry, data).expect_err("must fail closed");
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        let m = fs.metrics();
        assert_eq!((m.files_faulted, m.bytes_faulted, m.integrity_failures), (0, 0, 1));
    }

    #[test]
    fn nested_hierarchy_builds_without_fetching() {
        let fetcher = Arc::new(MemoryBaoFetcher::new());
        let m = manifest(vec![
            entry("bin/app", b"app", 0o755),
            entry("lib/libfoo.so", b"foo", 0o644),
            entry("share/doc/readme.txt", b"readme", 0o644),
            entry("share/doc/deep/er/file", b"deep", 0o644),
        ]);
        let fs = ZeroMatFuseFs::new(m, fetcher.clone()).expect("fs");
        assert_eq!(fs.metrics().files_exposed, 4);
        // root + bin, lib, share, share/doc, share/doc/deep, share/doc/deep/er + 4 files
        assert_eq!(fs.nodes.len(), 1 + 6 + 4);
        let root = fs.dir_children(ZERO_MAT_ROOT_INODE).expect("root");
        assert_eq!(root.keys().map(String::as_str).collect::<Vec<_>>(), ["bin", "lib", "share"]);
        assert_eq!(fetcher.fetch_count(), 0);
    }

    fn fuse_available() -> bool {
        Path::new("/dev/fuse").exists()
    }

    #[test]
    fn live_fuse_3_zero_materialization_lazy_fault_and_erofs() {
        assert!(fuse_available(), "/dev/fuse is required for the live FUSE 3 test");
        let big = big_payload();
        let fetcher = Arc::new(MemoryBaoFetcher::new());
        fetcher.insert(HELLO.to_vec());
        fetcher.insert(b"\x00\x01\x02 data blob".to_vec());
        fetcher.insert(big.clone());
        let m = manifest(vec![
            entry("bin/hello", HELLO, 0o755),
            entry("lib/data.bin", b"\x00\x01\x02 data blob", 0o644),
            entry("unused/big.bin", &big, 0o644),
        ]);

        let tmp = TempDir::new().expect("temp dir");
        let mountpoint = tmp.path().join("out");
        fs::create_dir_all(&mountpoint).expect("mountpoint");
        let handle = mount_zero_mat_fuse(m, fetcher.clone(), &mountpoint, 2).expect("mount zero-mat FUSE 3");
        let root = handle.mountpoint().to_path_buf();
        assert_eq!(handle.metrics().files_exposed, 3);

        // 1. readdir + stat at every level: zero bytes fetched.
        let mut top: Vec<String> = fs::read_dir(&root)
            .expect("readdir root")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        top.sort();
        assert_eq!(top, ["bin", "lib", "unused"]);
        assert!(fs::metadata(root.join("bin")).expect("stat bin").is_dir());
        let hello_meta = fs::metadata(root.join("bin/hello")).expect("stat hello");
        assert!(hello_meta.is_file());
        assert_eq!(hello_meta.len(), HELLO.len() as u64);
        assert_eq!(hello_meta.permissions().mode() & 0o777, 0o555);
        assert_eq!(fs::metadata(root.join("unused/big.bin")).expect("stat big").len(), big.len() as u64);
        assert_eq!(fs::metadata(root.join("lib/data.bin")).expect("stat data").permissions().mode() & 0o777, 0o444);
        assert_eq!(fs::read_dir(root.join("unused")).expect("readdir unused").count(), 1);
        let m0 = handle.metrics();
        assert_eq!(m0.files_faulted, 0, "ls/stat/readdir must not fault any file");
        assert_eq!(m0.bytes_faulted, 0);
        assert_eq!(fetcher.fetch_count(), 0);

        // 2. Read only bin/hello.
        let content = fs::read(root.join("bin/hello")).expect("read hello");
        assert_eq!(content, HELLO);
        let m1 = handle.metrics();
        assert_eq!(m1.files_faulted, 1);
        assert_eq!(m1.bytes_faulted, HELLO.len() as u64);
        assert_eq!(m1.integrity_failures, 0);
        assert_eq!(fetcher.fetch_count(), 1, "untouched siblings must have zero fetches");

        // 3. Exact (offset, size) slice reads, then the in-memory cache serves repeated reads.
        {
            use std::io::Read as _;
            use std::io::Seek as _;
            use std::io::SeekFrom;
            let mut f = fs::File::open(root.join("bin/hello")).expect("open hello");
            f.seek(SeekFrom::Start(3)).expect("seek");
            let mut buf = [0u8; 5];
            f.read_exact(&mut buf).expect("slice read");
            assert_eq!(&buf, &HELLO[3..8]);
        }
        assert_eq!(handle.metrics().files_faulted, 1);
        assert_eq!(fetcher.fetch_count(), 1);

        // 4. EROFS on every mutation.
        for err in [
            fs::write(root.join("new.txt"), b"nope").expect_err("create"),
            fs::write(root.join("bin/hello"), b"nope").expect_err("overwrite"),
            fs::create_dir(root.join("newdir")).expect_err("mkdir"),
            fs::remove_file(root.join("bin/hello")).expect_err("unlink"),
            fs::rename(root.join("bin/hello"), root.join("bin/moved")).expect_err("rename"),
            fs::set_permissions(root.join("bin/hello"), fs::Permissions::from_mode(0o777)).expect_err("chmod"),
        ] {
            assert_eq!(err.raw_os_error(), Some(libc::EROFS), "expected EROFS, got {err}");
        }

        // 5. Read the large file to verify multi-request reads and metrics.
        let big_read = fs::read(root.join("unused/big.bin")).expect("read big");
        assert_eq!(big_read, big);
        let m2 = handle.metrics();
        assert_eq!(m2.files_faulted, 2);
        assert_eq!(m2.bytes_faulted, (HELLO.len() + big.len()) as u64);
        assert_eq!(fetcher.fetch_count(), 2);
        assert!(m2.cache_hits >= 1, "multi-request read of big.bin must hit the cache");
        assert_eq!(fs::metadata(root.join("lib/data.bin")).expect("stat data").len(), 13);

        // 6. Clean unmount.
        handle.unmount().expect("clean unmount");
        assert!(fs::read_dir(&mountpoint).expect("plain dir after unmount").next().is_none());
    }

    #[test]
    fn live_fuse_3_tampered_blob_fails_closed_with_eio() {
        assert!(fuse_available(), "/dev/fuse is required for the live FUSE 3 test");
        let good = b"genuine artifact".to_vec();
        let fetcher = Arc::new(MemoryBaoFetcher::new());
        let evil = entry("bin/evil", &good, 0o755);
        fetcher.insert_unchecked(evil.blake3_hex.clone(), b"malicious payload".to_vec());
        let ok = entry("bin/ok", b"fine", 0o755);
        fetcher.insert(b"fine".to_vec());
        let m = manifest(vec![evil, ok]);

        let tmp = TempDir::new().expect("temp dir");
        let mountpoint = tmp.path().join("out");
        fs::create_dir_all(&mountpoint).expect("mountpoint");
        let handle = mount_zero_mat_fuse(m, fetcher, &mountpoint, 1).expect("mount");
        let root = handle.mountpoint().to_path_buf();

        let err = fs::read(root.join("bin/evil")).expect_err("tampered read must fail");
        assert_eq!(err.raw_os_error(), Some(libc::EIO), "got {err}");
        let metrics = handle.metrics();
        assert_eq!(metrics.files_faulted, 0);
        assert_eq!(metrics.bytes_faulted, 0);
        assert!(metrics.integrity_failures >= 1);
        // A healthy sibling still works.
        assert_eq!(fs::read(root.join("bin/ok")).expect("ok read"), b"fine");
        assert_eq!(handle.metrics().files_faulted, 1);
        handle.unmount().expect("unmount");
    }

    #[tokio::test]
    async fn iroh_ticket_fetcher_pulls_once_verifies_and_caches() {
        let tmp = TempDir::new().expect("temp dir");
        let src = tmp.path().join("payload.bin");
        let payload: Vec<u8> = (0..(40 * 1024)).map(|i| (i % 241) as u8).collect();
        fs::write(&src, &payload).expect("write payload");
        let share = mantle_iroh_mesh::start_sharing_file_ticket_with_options(&src, false, true)
            .await
            .expect("share ticket");

        let mut e = entry("lib/payload.bin", &payload, 0o644);
        e.blob_ticket = Some(share.ticket.clone());
        let mut wrong = e.clone();
        wrong.blake3_hex = blake3_hex_of(b"some other content");
        wrong.size_bytes = 18;

        let cache = tmp.path().join("cache");
        let fetcher = Arc::new(
            IrohTicketBaoFetcher::with_options(cache.clone(), false, true, Duration::from_secs(20)).expect("fetcher"),
        );
        let f2 = Arc::clone(&fetcher);
        let (e2, wrong2) = (e.clone(), wrong);
        let (first, second, pulls_after_cached, mismatch) = tokio::task::spawn_blocking(move || {
            let first = f2.fetch_verified_file(&e2);
            let second = f2.fetch_verified_file(&e2);
            let pulls_after_cached = f2.pull_count();
            let mismatch = f2.fetch_verified_file(&wrong2);
            (first, second, pulls_after_cached, mismatch)
        })
        .await
        .expect("join");
        assert_eq!(first.expect("first fault"), payload);
        assert_eq!(second.expect("cached fault"), payload);
        assert_eq!(pulls_after_cached, 1, "second fault must come from the cache file");
        assert!(cache.join(format!("{}.blob", e.blake3_hex)).is_file());
        let err = mismatch.expect_err("digest mismatch must fail closed");
        assert!(err.message().contains("integrity failure") || err.message().contains("iroh"), "{}", err.message());

        let f3 = Arc::clone(&fetcher);
        let mut no_ticket = e.clone();
        no_ticket.blob_ticket = None;
        no_ticket.blake3_hex = blake3_hex_of(b"zzz");
        let err = tokio::task::spawn_blocking(move || f3.fetch_verified_file(&no_ticket))
            .await
            .expect("join")
            .expect_err("no ticket");
        assert!(err.message().contains("no blob_ticket"));

        share.shutdown().await;
        tokio::task::spawn_blocking(move || drop(fetcher)).await.expect("drop fetcher");
    }
}
