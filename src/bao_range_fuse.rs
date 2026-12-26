//! Linux FUSE 3 read-only filesystem backed by live 16 KiB Bao chunk-range streaming over Iroh.
//!
//! Unlike full-file faulting, [`BaoRangeFuseFs`] exposes a nested directory tree from a
//! [`BaoRangeManifest`] with **zero bytes fetched** on mount, `stat`, or `readdir`, and on kernel
//! `read(ino, offset, size)` faults **only** the minimal missing 16 KiB Bao chunk groups via
//! [`mantle_iroh_mesh::fetch_bao_verified_byte_range_with_endpoint`] over a single persistent
//! Iroh QUIC endpoint. Verified 16 KiB chunk groups are cached per `(ino, chunk_group_index)`.
//!
//! All mutating operations fail closed with `EROFS`; Bao verification or transport failures
//! surface as `EIO`.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::CStr;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Duration;

use crunch_bootstrap_core::Blake3Hex;
use crunch_store::lazy_fuse::mount_readonly_fuse_session;
use crunch_store::lazy_fuse::readonly_statvfs;
use crunch_store::lazy_fuse::reject_write_open_flags;
use crunch_store::lazy_fuse::unmount_readonly_fuse_session;
use fuse_backend_rs::abi::fuse_abi::Attr;
use fuse_backend_rs::abi::fuse_abi::OpenOptions;
use fuse_backend_rs::abi::fuse_abi::stat64;
use fuse_backend_rs::abi::fuse_abi::statvfs64;
use fuse_backend_rs::api::filesystem::Context;
use fuse_backend_rs::api::filesystem::DirEntry;
use fuse_backend_rs::api::filesystem::Entry;
use fuse_backend_rs::api::filesystem::FileSystem;
use fuse_backend_rs::api::filesystem::FsOptions;
use fuse_backend_rs::api::filesystem::ZeroCopyWriter;
use fuse_backend_rs::transport::FuseSession;
use mantle_iroh_mesh::BAO_CHUNK_GROUP_BYTES;
use mantle_iroh_mesh::Blake3Hex as ContractBlake3Hex;
use mantle_iroh_mesh::DEFAULT_RANGE_FETCH_TIMEOUT;
use mantle_iroh_mesh::VerifiedBaoRangePage;
use mantle_iroh_mesh::bao_range_stream::BlobTicket;
use mantle_iroh_mesh::bao_range_stream::Endpoint;
use mantle_iroh_mesh::bind_range_client_endpoint;
use mantle_iroh_mesh::fetch_verified_bao_page_with_endpoint;
use mantle_iroh_mesh::parse_raw_blob_ticket;
use mantle_iroh_mesh::plan_elf_prefetch_ranges;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

/// Schema identifier for [`BaoRangeManifest`].
pub const BAO_RANGE_MANIFEST_SCHEMA_V1: &str = "mantle.bao-range-mount.v1";

/// Root directory inode number for [`BaoRangeFuseFs`].
pub const BAO_RANGE_ROOT_INODE: u64 = 1;

/// FUSE filesystem name shown in `/proc/mounts`.
const FUSE_FS_NAME: &str = "mantle-baorange";

/// Canonical deterministic timestamp (seconds since Unix epoch).
const BAO_RANGE_MTIME_SECS: u64 = 1;

/// Logical block size reported in `getattr` / `statfs` (matches 16 KiB Bao chunk group).
const FUSE_BLKSIZE: u32 = BAO_CHUNK_GROUP_BYTES as u32;

/// `st_blocks` unit size (512-byte sectors).
const STAT_SECTOR_BYTES: u64 = 512;

/// Maximum POSIX filename component length in bytes.
const MAX_COMPONENT_BYTES: usize = 255;

/// Maximum number of manifest entries accepted.
const MAX_MANIFEST_ENTRIES: usize = 1_000_000;

/// Maximum number of 16 KiB Bao chunk groups prefetched per ELF64 file on initial header fault.
const MAX_FUSE_ELF_PREFETCH_GROUPS: usize = 4;

/// One file exposed by [`BaoRangeManifest`], backed by a live Iroh `BlobTicket`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaoRangeFileEntry {
    /// Relative path inside the mount, `/`-separated (e.g. `models/weights.bin`).
    pub rel_path: String,
    /// Exact file size in bytes.
    pub size_bytes: u64,
    /// POSIX permission bits (write bits are masked: the mount is read-only).
    pub mode: u32,
    /// Lowercase 64-hex BLAKE3 root digest of the full file.
    pub blake3_hex: Blake3Hex,
    /// Live Iroh `BlobTicket` from which 16 KiB Bao chunk groups are fetched on demand.
    pub blob_ticket: String,
}

/// Manifest describing a virtual directory tree served via 16 KiB Bao chunk-range streaming.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaoRangeManifest {
    /// Must equal [`BAO_RANGE_MANIFEST_SCHEMA_V1`] (`"mantle.bao-range-mount.v1"`).
    pub schema: String,
    /// Files exposed in the mount.
    pub entries: Vec<BaoRangeFileEntry>,
}

/// Snapshot of live Bao chunk-range FUSE counters and bandwidth savings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct BaoRangeFuseMetrics {
    /// Regular files visible in the mount.
    pub files_exposed: u64,
    /// Number of 16 KiB Bao chunk groups fetched over Iroh QUIC on cache miss.
    pub chunk_faults: u64,
    /// Number of 16 KiB chunk group reads served from the in-memory `(ino, chunk_group_index)`
    /// cache.
    pub chunk_cache_hits: u64,
    /// Number of 16 KiB Bao chunk groups verified and prefetched via ELF64 lookahead planning.
    pub elf_prefetch_chunks: u64,
    /// Exact Bao-verified bytes transferred over QUIC across all chunk faults (payload + proofs).
    pub bao_bytes_transferred: u64,
    /// Sum of `size_bytes` across all files exposed by the manifest.
    pub total_virtual_bytes: u64,
    /// Percentage of `total_virtual_bytes` avoided over the wire (`0.0..=100.0`).
    pub bytes_saved_pct: f64,
}

#[derive(Debug, Default)]
struct AtomicBaoMetrics {
    chunk_faults: AtomicU64,
    chunk_cache_hits: AtomicU64,
    elf_prefetch_chunks: AtomicU64,
    bao_bytes_transferred: AtomicU64,
}

fn os_err(code: libc::c_int) -> io::Error {
    io::Error::from_raw_os_error(code)
}

pub(crate) fn split_rel_path(rel_path: &str) -> Result<Vec<&str>, RunError> {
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

pub(crate) fn shutdown_runtime_slot(slot: &mut Mutex<Option<tokio::runtime::Runtime>>) {
    let runtime = slot.get_mut().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(runtime) = runtime {
        // Shut down in background so dropping inside an outer Tokio runtime never panics.
        runtime.shutdown_background();
    }
}

pub(crate) fn readonly_opendir<T>(dir_check: io::Result<T>) -> io::Result<(Option<u64>, OpenOptions)> {
    dir_check?;
    Ok((None, OpenOptions::KEEP_CACHE | OpenOptions::CACHE_DIR))
}

pub(crate) fn readonly_readdir(
    children: &BTreeMap<String, u64>,
    offset: u64,
    mut dirent_type_for: impl FnMut(u64) -> io::Result<u32>,
    add_entry: &mut dyn FnMut(DirEntry) -> io::Result<usize>,
) -> io::Result<()> {
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    for (idx, (name, ino)) in children.iter().enumerate().skip(start) {
        let written = add_entry(DirEntry {
            ino: *ino,
            offset: (idx as u64).saturating_add(1),
            type_: dirent_type_for(*ino)?,
            name: name.as_bytes(),
        })?;
        if written == 0 {
            break;
        }
    }
    Ok(())
}

pub(crate) fn fmt_fuse_mount_handle(
    name: &str,
    mountpoint: &Path,
    metrics: &dyn std::fmt::Debug,
    f: &mut std::fmt::Formatter<'_>,
) -> std::fmt::Result {
    f.debug_struct(name)
        .field("mountpoint", &mountpoint)
        .field("metrics", metrics)
        .finish_non_exhaustive()
}

enum NodeKind {
    Dir {
        children: BTreeMap<String, u64>,
    },
    File {
        entry: BaoRangeFileEntry,
        ticket: BlobTicket,
        root_digest: ContractBlake3Hex,
    },
}

type ChunkCacheMap = BTreeMap<(u64, u64), Arc<Vec<u8>>>;

/// Read-only FUSE 3 filesystem streaming verified 16 KiB Bao chunk groups on demand over Iroh.
pub struct BaoRangeFuseFs {
    nodes: Vec<NodeKind>,
    chunk_cache: Mutex<ChunkCacheMap>,
    elf_prefetched: Mutex<BTreeSet<u64>>,
    endpoint: Endpoint,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    fetch_timeout: Duration,
    metrics: AtomicBaoMetrics,
    files_exposed: u64,
    total_virtual_bytes: u64,
}

impl std::fmt::Debug for BaoRangeFuseFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BaoRangeFuseFs")
            .field("nodes", &self.nodes.len())
            .field("files_exposed", &self.files_exposed)
            .field("total_virtual_bytes", &self.total_virtual_bytes)
            .finish_non_exhaustive()
    }
}

impl Drop for BaoRangeFuseFs {
    fn drop(&mut self) {
        shutdown_runtime_slot(&mut self.runtime);
    }
}

impl BaoRangeFuseFs {
    /// Construct the nested directory hierarchy and bind one persistent Iroh [`Endpoint`],
    /// fetching **zero** file bytes.
    pub fn new(manifest: BaoRangeManifest) -> Result<Self, RunError> {
        Self::with_options(manifest, false, false, DEFAULT_RANGE_FETCH_TIMEOUT)
    }

    /// Construct [`BaoRangeFuseFs`] with explicit relay, loopback, and per-chunk timeout controls.
    pub fn with_options(
        manifest: BaoRangeManifest,
        relay_enabled: bool,
        loopback_only: bool,
        fetch_timeout: Duration,
    ) -> Result<Self, RunError> {
        if manifest.schema != BAO_RANGE_MANIFEST_SCHEMA_V1 {
            return Err(RunError::Build(format!(
                "unsupported bao-range manifest schema '{}' (expected '{BAO_RANGE_MANIFEST_SCHEMA_V1}')",
                manifest.schema
            )));
        }
        if manifest.entries.len() > MAX_MANIFEST_ENTRIES {
            return Err(RunError::Build(format!(
                "bao-range manifest has {} entries, exceeding limit {MAX_MANIFEST_ENTRIES}",
                manifest.entries.len()
            )));
        }

        let mut nodes = vec![NodeKind::Dir {
            children: BTreeMap::new(),
        }];
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut files_exposed = 0u64;
        let mut total_virtual_bytes = 0u64;

        for entry in &manifest.entries {
            if !seen.insert(entry.rel_path.as_str()) {
                return Err(RunError::Build(format!("duplicate manifest rel_path '{}'", entry.rel_path)));
            }
            let ticket = parse_raw_blob_ticket(&entry.blob_ticket)
                .map_err(|err| RunError::Build(format!("entry '{}' has invalid blob_ticket: {err}", entry.rel_path)))?;
            let root_digest = ContractBlake3Hex::parse(entry.blake3_hex.as_str())
                .map_err(|err| RunError::Build(format!("entry '{}' has invalid blake3_hex: {err}", entry.rel_path)))?;
            let ticket_hash_hex = ticket.hash().to_hex().to_string();
            if ticket_hash_hex != root_digest.as_str() {
                return Err(RunError::Build(format!(
                    "entry '{}' blob_ticket hash '{ticket_hash_hex}' does not match manifest blake3_hex '{}'",
                    entry.rel_path, entry.blake3_hex
                )));
            }

            let components = split_rel_path(&entry.rel_path)?;
            let (file_name, dirs) = components
                .split_last()
                .ok_or_else(|| RunError::Build(format!("invalid manifest rel_path '{}'", entry.rel_path)))?;

            let mut parent_idx = 0usize;
            for dir in dirs {
                let existing = match &nodes[parent_idx] {
                    NodeKind::Dir { children } => children.get(*dir).copied(),
                    NodeKind::File { .. } => None,
                };
                parent_idx = if let Some(ino) = existing {
                    let idx = (ino - BAO_RANGE_ROOT_INODE) as usize;
                    if matches!(nodes[idx], NodeKind::File { .. }) {
                        return Err(RunError::Build(format!(
                            "manifest path '{}' uses file '{dir}' as a directory",
                            entry.rel_path
                        )));
                    }
                    idx
                } else {
                    let ino = nodes.len() as u64 + BAO_RANGE_ROOT_INODE;
                    nodes.push(NodeKind::Dir {
                        children: BTreeMap::new(),
                    });
                    if let NodeKind::Dir { children } = &mut nodes[parent_idx] {
                        children.insert((*dir).to_string(), ino);
                    }
                    (ino - BAO_RANGE_ROOT_INODE) as usize
                };
            }

            let ino = nodes.len() as u64 + BAO_RANGE_ROOT_INODE;
            if let NodeKind::Dir { children } = &mut nodes[parent_idx] {
                if children.contains_key(*file_name) {
                    return Err(RunError::Build(format!(
                        "manifest path '{}' collides with an existing directory",
                        entry.rel_path
                    )));
                }
                children.insert((*file_name).to_string(), ino);
            }
            nodes.push(NodeKind::File {
                entry: entry.clone(),
                ticket,
                root_digest,
            });
            files_exposed = files_exposed.saturating_add(1);
            total_virtual_bytes = total_virtual_bytes.saturating_add(entry.size_bytes);
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("mantle-baorange-iroh")
            .build()
            .map_err(|err| RunError::Internal(format!("building bao-range iroh runtime: {err}")))?;

        // Bind the persistent endpoint on the dedicated runtime without calling `block_on` on
        // the caller thread (safe whether the caller is sync or inside an outer Tokio runtime).
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        runtime.spawn(async move {
            let res = bind_range_client_endpoint(relay_enabled, loopback_only).await;
            let _ = tx.send(res);
        });
        let endpoint = rx
            .recv()
            .map_err(|err| RunError::Internal(format!("bao-range endpoint init channel closed: {err}")))?
            .map_err(|err| RunError::Internal(format!("binding persistent bao-range iroh endpoint: {err}")))?;

        Ok(Self {
            nodes,
            chunk_cache: Mutex::new(BTreeMap::new()),
            elf_prefetched: Mutex::new(BTreeSet::new()),
            endpoint,
            runtime: Mutex::new(Some(runtime)),
            fetch_timeout,
            metrics: AtomicBaoMetrics::default(),
            files_exposed,
            total_virtual_bytes,
        })
    }

    /// Snapshot current Bao chunk-range counters and bandwidth savings.
    #[must_use]
    pub fn metrics(&self) -> BaoRangeFuseMetrics {
        let chunk_faults = self.metrics.chunk_faults.load(Ordering::SeqCst);
        let chunk_cache_hits = self.metrics.chunk_cache_hits.load(Ordering::SeqCst);
        let elf_prefetch_chunks = self.metrics.elf_prefetch_chunks.load(Ordering::SeqCst);
        let bao_bytes_transferred = self.metrics.bao_bytes_transferred.load(Ordering::SeqCst);
        let bytes_saved_pct = if self.total_virtual_bytes == 0 {
            0.0
        } else {
            let saved = self.total_virtual_bytes.saturating_sub(bao_bytes_transferred);
            (saved as f64 / self.total_virtual_bytes as f64) * 100.0
        };
        BaoRangeFuseMetrics {
            files_exposed: self.files_exposed,
            chunk_faults,
            chunk_cache_hits,
            elf_prefetch_chunks,
            bao_bytes_transferred,
            total_virtual_bytes: self.total_virtual_bytes,
            bytes_saved_pct,
        }
    }

    fn node(&self, inode: u64) -> Option<&NodeKind> {
        let idx = usize::try_from(inode.checked_sub(BAO_RANGE_ROOT_INODE)?).ok()?;
        self.nodes.get(idx)
    }

    fn dir_children(&self, inode: u64) -> io::Result<&BTreeMap<String, u64>> {
        match self.node(inode).ok_or_else(|| os_err(libc::ENOENT))? {
            NodeKind::Dir { children } => Ok(children),
            NodeKind::File { .. } => Err(os_err(libc::ENOTDIR)),
        }
    }

    fn attr_of(ino: u64, kind: &NodeKind) -> Attr {
        let (size, mode, nlink) = match kind {
            NodeKind::Dir { .. } => (0, libc::S_IFDIR | 0o555, 2),
            NodeKind::File { entry, .. } => {
                let perms = (entry.mode & 0o555) | 0o400;
                (entry.size_bytes, libc::S_IFREG | perms, 1)
            }
        };
        Attr {
            ino,
            size,
            blocks: size.div_ceil(STAT_SECTOR_BYTES),
            atime: BAO_RANGE_MTIME_SECS,
            mtime: BAO_RANGE_MTIME_SECS,
            ctime: BAO_RANGE_MTIME_SECS,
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

    fn entry_of(ino: u64, kind: &NodeKind) -> Entry {
        Entry {
            inode: ino,
            generation: 0,
            attr: Self::attr_of(ino, kind).into(),
            attr_flags: 0,
            attr_timeout: Duration::MAX,
            entry_timeout: Duration::MAX,
        }
    }

    fn dirent_type(kind: &NodeKind) -> u32 {
        match kind {
            NodeKind::Dir { .. } => u32::from(libc::DT_DIR),
            NodeKind::File { .. } => u32::from(libc::DT_REG),
        }
    }

    fn validate_verified_page(
        entry: &BaoRangeFileEntry,
        chunk_group_index: u64,
        expected_len: usize,
        page: VerifiedBaoRangePage,
    ) -> io::Result<(Vec<u8>, u64)> {
        if page.total_blob_bytes() != entry.size_bytes
            || page.bytes().len() != expected_len
            || page.chunk_group_index() != chunk_group_index
        {
            tracing::error!(
                path = %entry.rel_path,
                expected_total = entry.size_bytes,
                actual_total = page.total_blob_bytes(),
                expected_len,
                actual_len = page.bytes().len(),
                expected_group = chunk_group_index,
                actual_group = page.chunk_group_index(),
                "VerifiedBaoRangePage geometry mismatch (fail-closed)"
            );
            return Err(os_err(libc::EIO));
        }
        let proof_bytes = page.proof_bytes_verified();
        Ok((page.into_bytes(), proof_bytes))
    }

    fn prefetch_elf_segments_for_header(
        &self,
        ino: u64,
        entry: &BaoRangeFileEntry,
        ticket: &BlobTicket,
        root_digest: &ContractBlake3Hex,
        header_bytes: &[u8],
        handle: &tokio::runtime::Handle,
    ) {
        let windows = plan_elf_prefetch_ranges(header_bytes, entry.size_bytes);
        if windows.is_empty() {
            return;
        }
        {
            let mut prefetched = self.elf_prefetched.lock().unwrap_or_else(PoisonError::into_inner);
            if !prefetched.insert(ino) {
                return;
            }
        }

        let mut target_groups: Vec<u64> = Vec::new();
        {
            let cache = self.chunk_cache.lock().unwrap_or_else(PoisonError::into_inner);
            for (win_offset, win_len) in windows {
                if win_len == 0 || target_groups.len() >= MAX_FUSE_ELF_PREFETCH_GROUPS {
                    break;
                }
                let first_group = win_offset / BAO_CHUNK_GROUP_BYTES;
                let last_group = win_offset.saturating_add(win_len - 1) / BAO_CHUNK_GROUP_BYTES;
                for group_idx in first_group..=last_group {
                    if target_groups.len() >= MAX_FUSE_ELF_PREFETCH_GROUPS {
                        break;
                    }
                    if group_idx == 0 || cache.contains_key(&(ino, group_idx)) || target_groups.contains(&group_idx) {
                        continue;
                    }
                    target_groups.push(group_idx);
                }
            }
        }

        for group_idx in target_groups {
            let Some(group_start) = group_idx.checked_mul(BAO_CHUNK_GROUP_BYTES) else {
                continue;
            };
            if group_start >= entry.size_bytes {
                continue;
            }
            let Ok(expected_len) =
                usize::try_from(entry.size_bytes.saturating_sub(group_start).min(BAO_CHUNK_GROUP_BYTES))
            else {
                continue;
            };
            let Ok(page) = handle.block_on(fetch_verified_bao_page_with_endpoint(
                &self.endpoint,
                ticket,
                root_digest,
                group_start,
                expected_len,
                self.fetch_timeout,
            )) else {
                continue;
            };
            let Ok((bytes, proof_bytes)) = Self::validate_verified_page(entry, group_idx, expected_len, page) else {
                continue;
            };

            let mut cache = self.chunk_cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let std::collections::btree_map::Entry::Vacant(slot) = cache.entry((ino, group_idx)) {
                slot.insert(Arc::new(bytes));
                self.metrics.elf_prefetch_chunks.fetch_add(1, Ordering::SeqCst);
                self.metrics.bao_bytes_transferred.fetch_add(proof_bytes, Ordering::SeqCst);
            }
        }
    }

    /// Return the verified 16 KiB chunk group `(ino, chunk_group_index)`, serving from cache on
    /// hit or faulting only that single 16 KiB Bao chunk group as a sealed [`VerifiedBaoRangePage`]
    /// over the persistent Iroh endpoint.
    fn get_or_fault_chunk_group(
        &self,
        ino: u64,
        entry: &BaoRangeFileEntry,
        ticket: &BlobTicket,
        root_digest: &ContractBlake3Hex,
        chunk_group_index: u64,
    ) -> io::Result<Arc<Vec<u8>>> {
        if let Some(cached) = self
            .chunk_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(ino, chunk_group_index))
            .cloned()
        {
            self.metrics.chunk_cache_hits.fetch_add(1, Ordering::SeqCst);
            return Ok(cached);
        }

        let group_start = chunk_group_index.checked_mul(BAO_CHUNK_GROUP_BYTES).ok_or_else(|| os_err(libc::EIO))?;
        if group_start >= entry.size_bytes {
            return Ok(Arc::new(Vec::new()));
        }
        let expected_len = usize::try_from(entry.size_bytes.saturating_sub(group_start).min(BAO_CHUNK_GROUP_BYTES))
            .map_err(|_| os_err(libc::EIO))?;

        let handle = {
            let guard = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
            guard.as_ref().ok_or_else(|| os_err(libc::EIO))?.handle().clone()
        };

        let page = handle
            .block_on(fetch_verified_bao_page_with_endpoint(
                &self.endpoint,
                ticket,
                root_digest,
                group_start,
                expected_len,
                self.fetch_timeout,
            ))
            .map_err(|err| {
                tracing::error!(
                    path = %entry.rel_path,
                    chunk_group = chunk_group_index,
                    error = %err,
                    "Bao chunk-range fault failed (fail-closed)"
                );
                os_err(libc::EIO)
            })?;

        let (bytes, proof_bytes) = Self::validate_verified_page(entry, chunk_group_index, expected_len, page)?;

        self.metrics.chunk_faults.fetch_add(1, Ordering::SeqCst);
        self.metrics.bao_bytes_transferred.fetch_add(proof_bytes, Ordering::SeqCst);

        let chunk = Arc::new(bytes);
        self.chunk_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((ino, chunk_group_index), Arc::clone(&chunk));

        if chunk_group_index == 0 {
            self.prefetch_elf_segments_for_header(ino, entry, ticket, root_digest, &chunk, &handle);
        }

        Ok(chunk)
    }
}

impl FileSystem for BaoRangeFuseFs {
    type Inode = u64;
    type Handle = u64;

    fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
        let wanted = FsOptions::ASYNC_READ
            | FsOptions::DO_READDIRPLUS
            | FsOptions::READDIRPLUS_AUTO
            | FsOptions::PARALLEL_DIROPS;
        Ok(wanted & capable)
    }

    fn lookup(&self, _ctx: &Context, parent: Self::Inode, name: &CStr) -> io::Result<Entry> {
        let children = self.dir_children(parent)?;
        let Ok(name_str) = name.to_str() else {
            return Err(os_err(libc::ENOENT));
        };
        let ino = *children.get(name_str).ok_or_else(|| os_err(libc::ENOENT))?;
        let node = self.node(ino).ok_or_else(|| os_err(libc::ENOENT))?;
        Ok(Self::entry_of(ino, node))
    }

    fn getattr(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Option<Self::Handle>,
    ) -> io::Result<(stat64, Duration)> {
        let node = self.node(inode).ok_or_else(|| os_err(libc::ENOENT))?;
        Ok((Self::attr_of(inode, node).into(), Duration::MAX))
    }

    fn opendir(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _flags: u32,
    ) -> io::Result<(Option<Self::Handle>, OpenOptions)> {
        readonly_opendir(self.dir_children(inode))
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
        readonly_readdir(
            children,
            offset,
            |ino| self.node(ino).map(Self::dirent_type).ok_or_else(|| os_err(libc::EIO)),
            add_entry,
        )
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
                Self::entry_of(*ino, node),
            )?;
            if written == 0 {
                break;
            }
        }
        Ok(())
    }

    fn open(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        flags: u32,
        _fuse_flags: u32,
    ) -> io::Result<(Option<Self::Handle>, OpenOptions, Option<u32>)> {
        reject_write_open_flags(flags)?;
        match self.node(inode).ok_or_else(|| os_err(libc::ENOENT))? {
            NodeKind::Dir { .. } => Err(os_err(libc::EISDIR)),
            // DIRECT_IO disables speculative kernel readahead so every read(offset, size)
            // faults ONLY the minimal touched 16 KiB Bao chunk groups and consults our
            // verified per-chunk cache.
            NodeKind::File { .. } => Ok((None, OpenOptions::DIRECT_IO, None)),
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
        let NodeKind::File {
            entry,
            ticket,
            root_digest,
        } = self.node(inode).ok_or_else(|| os_err(libc::ENOENT))?
        else {
            return Err(os_err(libc::EISDIR));
        };
        if size == 0 || offset >= entry.size_bytes {
            return Ok(0);
        }

        let read_end = offset.saturating_add(u64::from(size)).min(entry.size_bytes);
        let read_len = usize::try_from(read_end - offset).map_err(|_| os_err(libc::EIO))?;
        let first_group = offset / BAO_CHUNK_GROUP_BYTES;
        let last_group = (read_end - 1) / BAO_CHUNK_GROUP_BYTES;

        let mut out = Vec::with_capacity(read_len);
        for group_idx in first_group..=last_group {
            let chunk = self.get_or_fault_chunk_group(inode, entry, ticket, root_digest, group_idx)?;
            let group_start = group_idx * BAO_CHUNK_GROUP_BYTES;
            let group_end = group_start + chunk.len() as u64;
            let slice_start = offset.max(group_start);
            let slice_end = read_end.min(group_end);
            if slice_start < slice_end {
                let rel_start = (slice_start - group_start) as usize;
                let rel_end = (slice_end - group_start) as usize;
                out.extend_from_slice(&chunk[rel_start..rel_end]);
            }
        }

        w.write_all(&out)?;
        Ok(out.len())
    }

    fn statfs(&self, _ctx: &Context, _inode: Self::Inode) -> io::Result<statvfs64> {
        Ok(readonly_statvfs(FUSE_BLKSIZE, 0, self.nodes.len() as u64, MAX_COMPONENT_BYTES as u64))
    }

    crunch_store::impl_readonly_fuse_ops!();
}

/// Active FUSE 3 mount of a [`BaoRangeFuseFs`].
///
/// Unmounts cleanly and joins all worker threads on [`Self::unmount`] or [`Drop`].
pub struct BaoRangeMountHandle {
    mountpoint: PathBuf,
    fs: Arc<BaoRangeFuseFs>,
    session: Mutex<Option<FuseSession>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for BaoRangeMountHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt_fuse_mount_handle("BaoRangeMountHandle", &self.mountpoint, &self.fs.metrics(), f)
    }
}

impl BaoRangeMountHandle {
    /// Canonical path where the Bao chunk-range filesystem is mounted.
    #[must_use]
    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    /// Current Bao chunk-range counters and bandwidth savings.
    #[must_use]
    pub fn metrics(&self) -> BaoRangeFuseMetrics {
        self.fs.metrics()
    }

    /// Unmount the FUSE filesystem, wake any waiting worker threads, and join them.
    pub fn unmount(self) -> Result<(), RunError> {
        self.unmount_inner()
    }

    fn unmount_inner(&self) -> Result<(), RunError> {
        unmount_readonly_fuse_session(
            &self.session,
            &self.workers,
            &self.mountpoint,
            "bao-range FUSE",
            RunError::Internal,
        )
    }
}

impl Drop for BaoRangeMountHandle {
    fn drop(&mut self) {
        if let Err(err) = self.unmount_inner() {
            tracing::error!(
                mountpoint = %self.mountpoint.display(),
                error = %err.message(),
                "failed to unmount bao-range FUSE on drop"
            );
        }
    }
}

/// Mount `manifest` at `mountpoint` as a read-only, 16 KiB Bao chunk-range streaming FUSE 3 mount.
///
/// Spawns `num_threads.max(1)` FUSE worker threads sharing a single persistent Iroh endpoint.
pub fn mount_bao_range_fuse(
    manifest: BaoRangeManifest,
    mountpoint: &Path,
    num_threads: usize,
) -> Result<BaoRangeMountHandle, RunError> {
    mount_bao_range_fuse_with_options(manifest, mountpoint, num_threads, false, false, DEFAULT_RANGE_FETCH_TIMEOUT)
}

/// Same as [`mount_bao_range_fuse`], with explicit relay, loopback, and per-chunk timeout controls.
pub fn mount_bao_range_fuse_with_options(
    manifest: BaoRangeManifest,
    mountpoint: &Path,
    num_threads: usize,
    relay_enabled: bool,
    loopback_only: bool,
    fetch_timeout: Duration,
) -> Result<BaoRangeMountHandle, RunError> {
    let fs = Arc::new(BaoRangeFuseFs::with_options(manifest, relay_enabled, loopback_only, fetch_timeout)?);
    let (canonical_mountpoint, session, workers) = mount_readonly_fuse_session(
        Arc::clone(&fs),
        mountpoint,
        FUSE_FS_NAME,
        "mantle-baorange-fuse",
        "bao-range FUSE",
        num_threads,
        RunError::Internal,
    )?;

    Ok(BaoRangeMountHandle {
        mountpoint: canonical_mountpoint,
        fs,
        session: Mutex::new(Some(session)),
        workers: Mutex::new(workers),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read as _;
    use std::io::Seek as _;
    use std::io::SeekFrom;
    use std::os::unix::fs::PermissionsExt as _;

    use tempfile::TempDir;

    use super::*;

    fn patterned_256k() -> Vec<u8> {
        (0usize..(256 * 1024)).map(|i| ((i.wrapping_mul(37) ^ (i >> 7)) & 0xff) as u8).collect()
    }

    fn fuse_available() -> bool {
        Path::new("/dev/fuse").exists()
    }

    #[test]
    fn manifest_serde_and_validation_rejects_bad_schema_paths_and_tickets() {
        let m = BaoRangeManifest {
            schema: BAO_RANGE_MANIFEST_SCHEMA_V1.to_string(),
            entries: vec![BaoRangeFileEntry {
                rel_path: "data/weights.bin".to_string(),
                size_bytes: 262_144,
                mode: 0o644,
                blake3_hex: Blake3Hex::new("a".repeat(64)).expect("valid blake3"),
                blob_ticket: "not-a-valid-ticket".to_string(),
            }],
        };
        let json = serde_json::to_string(&m).expect("serialize");
        assert_eq!(serde_json::from_str::<BaoRangeManifest>(&json).expect("deserialize"), m);

        let err = BaoRangeFuseFs::new(m.clone()).expect_err("invalid ticket must fail");
        assert!(err.message().contains("invalid blob_ticket"));

        let mut bad_schema = m;
        bad_schema.schema = "other.v1".to_string();
        let err = BaoRangeFuseFs::new(bad_schema).expect_err("bad schema must fail");
        assert!(err.message().contains("unsupported bao-range manifest schema"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_fuse_3_bao_range_256k_faults_only_single_chunk_caches_and_enforces_erofs() {
        assert!(fuse_available(), "/dev/fuse is required for the live FUSE 3 Bao chunk-range test");

        let tmp = TempDir::new().expect("tempdir");
        let src_path = tmp.path().join("blob256k.bin");
        let payload = patterned_256k();
        fs::write(&src_path, &payload).expect("write 256k source file");

        let share = mantle_iroh_mesh::start_sharing_file_ticket_with_options(&src_path, false, true)
            .await
            .expect("share 256k file over live Iroh");

        let manifest = BaoRangeManifest {
            schema: BAO_RANGE_MANIFEST_SCHEMA_V1.to_string(),
            entries: vec![BaoRangeFileEntry {
                rel_path: "models/blob256k.bin".to_string(),
                size_bytes: payload.len() as u64,
                mode: 0o644,
                blake3_hex: Blake3Hex::new(share.hash_hex.clone()).expect("valid blake3"),
                blob_ticket: share.ticket.clone(),
            }],
        };

        let mountpoint = tmp.path().join("mnt");
        fs::create_dir_all(&mountpoint).expect("create mountpoint");

        let handle = mount_bao_range_fuse(manifest, &mountpoint, 2).expect("mount bao-range FUSE 3");
        let root = handle.mountpoint().to_path_buf();
        let file_path = root.join("models/blob256k.bin");

        // 1. stat + readdir -> 0 chunk faults, 0 bytes transferred.
        let top_entries: Vec<String> = fs::read_dir(&root)
            .expect("readdir root")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(top_entries, ["models"]);
        let sub_entries: Vec<String> = fs::read_dir(root.join("models"))
            .expect("readdir models")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(sub_entries, ["blob256k.bin"]);

        let meta = fs::metadata(&file_path).expect("stat blob256k.bin");
        assert!(meta.is_file());
        assert_eq!(meta.len(), payload.len() as u64);
        assert_eq!(meta.permissions().mode() & 0o777, 0o444);

        let m0 = handle.metrics();
        assert_eq!(m0.files_exposed, 1);
        assert_eq!(m0.total_virtual_bytes, payload.len() as u64);
        assert_eq!(m0.chunk_faults, 0, "stat/readdir must not fault any chunk");
        assert_eq!(m0.bao_bytes_transferred, 0);

        // 2. seek(196608) + read(4096) -> exact match, chunk_faults == 1, <= 32768 bytes, >= 80% saved.
        let offset: u64 = 196_608;
        let mut buf1 = vec![0u8; 4096];
        {
            let mut f = fs::File::open(&file_path).expect("open mounted file");
            f.seek(SeekFrom::Start(offset)).expect("seek 196608");
            f.read_exact(&mut buf1).expect("read 4096 bytes");
        }
        assert_eq!(buf1, &payload[offset as usize..(offset as usize + 4096)]);

        let m1 = handle.metrics();
        assert_eq!(m1.chunk_faults, 1, "must fault exactly 1 Bao chunk group");
        assert!(
            m1.bao_bytes_transferred > 0 && m1.bao_bytes_transferred <= 32_768,
            "expected <= 32768 Bao bytes transferred, got {}",
            m1.bao_bytes_transferred
        );
        assert!(m1.bytes_saved_pct >= 80.0, "expected >= 80.0% bytes saved, got {:.2}%", m1.bytes_saved_pct);

        // 3. Second read of same offset -> chunk_cache_hits >= 1, chunk_faults unchanged!
        let mut buf2 = vec![0u8; 4096];
        {
            let mut f = fs::File::open(&file_path).expect("reopen mounted file");
            f.seek(SeekFrom::Start(offset)).expect("seek 196608 again");
            f.read_exact(&mut buf2).expect("read 4096 bytes from cache");
        }
        assert_eq!(buf2, buf1);

        let m2 = handle.metrics();
        assert!(
            m2.chunk_cache_hits >= 1,
            "second read of same chunk group must hit cache, got {}",
            m2.chunk_cache_hits
        );
        assert_eq!(m2.chunk_faults, m1.chunk_faults, "cached read must not trigger additional chunk faults");
        assert_eq!(m2.bao_bytes_transferred, m1.bao_bytes_transferred);

        // 4. Write attempts -> EROFS.
        for err in [
            fs::write(root.join("new.txt"), b"nope").expect_err("create"),
            fs::write(&file_path, b"nope").expect_err("overwrite"),
            fs::create_dir(root.join("newdir")).expect_err("mkdir"),
            fs::remove_file(&file_path).expect_err("unlink"),
        ] {
            assert_eq!(err.raw_os_error(), Some(libc::EROFS), "expected EROFS, got {err}");
        }

        // 5. Clean unmount.
        handle.unmount().expect("clean unmount");
        assert!(fs::read_dir(&mountpoint).expect("empty mountpoint dir after unmount").next().is_none());

        share.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_fuse_3_elf64_header_fault_prefetches_verified_text_segment_into_cache() {
        assert!(fuse_available(), "/dev/fuse is required for the live FUSE 3 ELF prefetch test");

        // Build a 1 MiB ELF64 image with executable .text at 128 KiB and .rodata at 512 KiB.
        let total_len: usize = 1024 * 1024;
        let text_off: u64 = 128 * 1024;
        let rodata_off: u64 = 512 * 1024;
        let mut elf = vec![0u8; total_len];
        for (i, byte) in elf.iter_mut().enumerate().skip(16_384) {
            *byte = ((i.wrapping_mul(19) ^ (i >> 5)) & 0xff) as u8;
        }
        elf[0..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
        elf[24..32].copy_from_slice(&0x0042_0000u64.to_le_bytes()); // e_entry
        elf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        elf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        elf[56..58].copy_from_slice(&2u16.to_le_bytes()); // e_phnum

        // Phdr 0: PT_LOAD PF_R|PF_X (.text at 128 KiB, 64 KiB)
        let ph0 = 64usize;
        elf[ph0..ph0 + 4].copy_from_slice(&1u32.to_le_bytes());
        elf[ph0 + 4..ph0 + 8].copy_from_slice(&5u32.to_le_bytes());
        elf[ph0 + 8..ph0 + 16].copy_from_slice(&text_off.to_le_bytes());
        elf[ph0 + 16..ph0 + 24].copy_from_slice(&0x0042_0000u64.to_le_bytes());
        elf[ph0 + 32..ph0 + 40].copy_from_slice(&(64 * 1024u64).to_le_bytes());
        elf[ph0 + 40..ph0 + 48].copy_from_slice(&(64 * 1024u64).to_le_bytes());

        // Phdr 1: PT_LOAD PF_R (.rodata at 512 KiB, 64 KiB)
        let ph1 = 64 + 56;
        elf[ph1..ph1 + 4].copy_from_slice(&1u32.to_le_bytes());
        elf[ph1 + 4..ph1 + 8].copy_from_slice(&4u32.to_le_bytes());
        elf[ph1 + 8..ph1 + 16].copy_from_slice(&rodata_off.to_le_bytes());
        elf[ph1 + 16..ph1 + 24].copy_from_slice(&0x0080_0000u64.to_le_bytes());
        elf[ph1 + 32..ph1 + 40].copy_from_slice(&(64 * 1024u64).to_le_bytes());
        elf[ph1 + 40..ph1 + 48].copy_from_slice(&(64 * 1024u64).to_le_bytes());

        let tmp = TempDir::new().expect("tempdir");
        let src_path = tmp.path().join("app.elf");
        fs::write(&src_path, &elf).expect("write ELF source");

        let share = mantle_iroh_mesh::start_sharing_file_ticket_with_options(&src_path, false, true)
            .await
            .expect("share ELF over loopback Iroh");

        let manifest = BaoRangeManifest {
            schema: BAO_RANGE_MANIFEST_SCHEMA_V1.to_string(),
            entries: vec![BaoRangeFileEntry {
                rel_path: "bin/app".to_string(),
                size_bytes: elf.len() as u64,
                mode: 0o555,
                blake3_hex: Blake3Hex::new(share.hash_hex.clone()).expect("valid blake3"),
                blob_ticket: share.ticket.clone(),
            }],
        };

        let mountpoint = tmp.path().join("mnt-elf");
        fs::create_dir_all(&mountpoint).expect("create mountpoint");
        let handle = mount_bao_range_fuse_with_options(manifest, &mountpoint, 2, false, true, Duration::from_secs(30))
            .expect("mount ELF bao-range FUSE");
        let elf_file = handle.mountpoint().join("bin/app");

        // 1. Read ELF header (64 bytes at offset 0) -> faults chunk 0 and prefetches .text/.rodata.
        let mut hdr = [0u8; 64];
        {
            let mut f = fs::File::open(&elf_file).expect("open mounted ELF");
            f.read_exact(&mut hdr).expect("read ELF header");
        }
        assert_eq!(&hdr, &elf[..64]);

        let m_after_hdr = handle.metrics();
        assert_eq!(m_after_hdr.chunk_faults, 1);
        assert!(
            m_after_hdr.elf_prefetch_chunks >= 2,
            "expected ELF lookahead prefetch of .text/.rodata chunks, got {}",
            m_after_hdr.elf_prefetch_chunks
        );
        assert!(m_after_hdr.bytes_saved_pct >= 85.0);

        // 2. Read executable .text page at 128 KiB -> served directly from prefetched cache!
        let mut text_buf = vec![0u8; 4096];
        {
            let mut f = fs::File::open(&elf_file).expect("reopen mounted ELF");
            f.seek(SeekFrom::Start(text_off)).expect("seek .text");
            f.read_exact(&mut text_buf).expect("read prefetched .text");
        }
        assert_eq!(text_buf, &elf[text_off as usize..text_off as usize + 4096]);

        let m_after_text = handle.metrics();
        assert_eq!(m_after_text.chunk_faults, 1, "prefetched .text read must not incur a new fault");
        assert!(m_after_text.chunk_cache_hits >= 1, "prefetched .text must hit verified cache");

        handle.unmount().expect("clean unmount");
        share.shutdown().await;
    }
}
