#![forbid(unsafe_code)]
//! Zero-copy store-backed `BlobService` adapter.
//!
//! Wraps a local `BlobService` (`<state_dir>/blobs`) with a compact, crash-safe
//! metadata index (`<state_dir>/store-backed-blobs.index`) mapping BLAKE3 file
//! digests directly to immutable regular files already materialized under
//! `<store-prefix>`.
//!
//! - Writes (`open_write`) always go to the wrapped `BlobService` unchanged.
//! - Reads (`has`, `chunks`, `open_read`) check the wrapped `BlobService` first, falling back to
//!   verified on-disk store files without duplicating payloads into `<state_dir>/blobs`.
//! - Every read enforces strict symlink containment under the canonical store root and exact
//!   byte-length verification, failing closed if a backing file is missing, replaced by a symlink,
//!   escapes `<store-prefix>`, or changes size.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::SystemTime;

use async_trait::async_trait;
use serde::Deserialize;
use serde::Serialize;
use snix_castore::B3Digest;
use snix_castore::blobservice::BlobReader;
use snix_castore::blobservice::BlobService;
use snix_castore::blobservice::BlobWriter;
use snix_castore::proto::stat_blob_response::ChunkMeta;
use snix_castore::service_provenance::LayeredRead;
use tokio::sync::watch;

use crate::Error;

/// On-disk filename of the compact store-backed blob index inside `<state_dir>`.
pub const STORE_BACKED_BLOBS_INDEX_FILENAME: &str = "store-backed-blobs.index";
const STORE_BACKED_BLOBS_INDEX_LOCK_FILENAME: &str = "store-backed-blobs.index.lock";

const INDEX_MAGIC: &[u8; 12] = b"MANTLEZCB1\0\0";
const INDEX_VERSION_V1: u32 = 1;
const INDEX_VERSION_V2: u32 = 2;
const INDEX_HEADER_BYTES: usize = 16;
const MAX_STORE_BACKED_INDEX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_STORE_BACKED_INDEX_ENTRIES: usize = 4_000_000;
const MAX_RELATIVE_PATH_BYTES: usize = 4_096;
const INDEX_ACTOR_CHANNEL_CAPACITY: usize = 128;
const FORCE_FULL_BLOB_REHASH_ENV: &str = "MANTLE_FORCE_FULL_BLOB_REHASH";
/// Minimum age (in seconds) of a file's `ctime` before admitting an
/// `ImmutableStatStamp` (racy-git protection against coarse filesystem
/// timestamp granularity).
const MIN_IMMUTABLE_STAMP_CTIME_AGE_SECS: u64 = 1;
const BLOB_VERIFY_READ_BUFFER_BYTES: usize = 65_536;

/// Result of a fast-path immutable stat-stamp check on one `StoreBackedBlobService` layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FastStatCheck {
    /// The digest is served by this layer's store-backed file and its
    /// `ImmutableStatStamp` matched 100% (read-only regular file, exact length,
    /// unchanged `(dev, ino, mtime, ctime)`).
    Hit,
    /// The digest is owned by this layer (either in `self.inner` or in this
    /// layer's store-backed index) and MUST undergo full verification; callers
    /// MUST stop iterating lower overlay base layers.
    MustFullVerify,
    /// The digest is not present in this layer at all; callers may check the
    /// next overlay base layer.
    NotInLayer,
}

/// Tamper-evident filesystem metadata stamp captured for a strictly read-only
/// (`mode & 0o222 == 0` on Unix) regular file whose full BLAKE3 digest was
/// already verified.
///
/// Any `chmod +w` -> overwrite -> `chmod 0444` sequence mutates kernel `ctime`,
/// invalidating the stamp and forcing full streaming BLAKE3 verification.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ImmutableStatStamp {
    pub dev: u64,
    pub ino: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub ctime_secs: i64,
    pub ctime_nanos: u32,
}

impl ImmutableStatStamp {
    pub(crate) fn from_readonly_regular_metadata(meta: &fs::Metadata) -> Option<Self> {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if (meta.mode() & 0o222) != 0 {
                return None;
            }
            let mtime_nanos = u32::try_from(meta.mtime_nsec()).ok()?;
            let ctime_nanos = u32::try_from(meta.ctime_nsec()).ok()?;
            Some(Self {
                dev: meta.dev(),
                ino: meta.ino(),
                mtime_secs: meta.mtime(),
                mtime_nanos,
                ctime_secs: meta.ctime(),
                ctime_nanos,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            None
        }
    }

    /// Produce an fd-verified `ImmutableStatStamp` from `fstat` snapshots taken
    /// immediately before and after streaming-hashing the same open file
    /// descriptor, enforcing the racy-git age guard (`ctime <= now - 1s`).
    pub fn from_verified_fd_pair(pre_fstat: &fs::Metadata, post_fstat: &fs::Metadata, now: SystemTime) -> Option<Self> {
        if pre_fstat.len() != post_fstat.len() {
            return None;
        }
        let pre_stamp = Self::from_readonly_regular_metadata(pre_fstat)?;
        let post_stamp = Self::from_readonly_regular_metadata(post_fstat)?;
        if pre_stamp != post_stamp {
            return None;
        }
        if !stamp_ctime_satisfies_age_guard(&post_stamp, now) {
            return None;
        }
        Some(post_stamp)
    }
}

fn stamp_ctime_satisfies_age_guard(stamp: &ImmutableStatStamp, now: SystemTime) -> bool {
    if stamp.ctime_secs < 0 {
        return false;
    }
    let Ok(now_since_epoch) = now.duration_since(SystemTime::UNIX_EPOCH) else {
        return false;
    };
    let Ok(now_secs) = i64::try_from(now_since_epoch.as_secs()) else {
        return false;
    };
    let now_nanos = now_since_epoch.subsec_nanos();
    let age_secs = i64::try_from(MIN_IMMUTABLE_STAMP_CTIME_AGE_SECS).unwrap_or(1);
    let Some(cutoff_secs) = now_secs.checked_sub(age_secs) else {
        return false;
    };
    (stamp.ctime_secs, stamp.ctime_nanos) <= (cutoff_secs, now_nanos)
}

/// One immutable on-disk file location backing a castore BLAKE3 blob digest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StoreBackedBlobRecord {
    /// Clean slash-separated relative path under `<store-prefix>`
    /// (e.g. `<32-nixbase32>-<name>` or `<32-nixbase32>-<name>/bin/tool`).
    pub relative_path: String,
    /// Exact observed file length in bytes.
    pub size: u64,
    /// Optional fd-verified immutable stat stamp captured during streaming
    /// BLAKE3 verification on the same open file descriptor.
    #[serde(default)]
    pub immutable_stat_stamp: Option<ImmutableStatStamp>,
}

#[derive(Serialize, Deserialize)]
struct DiskIndexEntryV1 {
    digest: [u8; 32],
    relative_path: String,
    size: u64,
}

#[derive(Serialize, Deserialize)]
struct DiskIndexEntryV2 {
    digest: [u8; 32],
    relative_path: String,
    size: u64,
    #[serde(default)]
    immutable_stat_stamp: Option<ImmutableStatStamp>,
}

fn force_full_blob_rehash_enabled() -> bool {
    std::env::var_os(FORCE_FULL_BLOB_REHASH_ENV)
        .and_then(|value| value.into_string().ok())
        .is_some_and(|value| {
            let trimmed = value.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct IndexDiskStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

impl IndexDiskStamp {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            }
        }
    }
}

/// Immutable RCU snapshot of the in-memory store-backed blob index.
///
/// Readers load an `Arc<StoreBackedBlobIndex>` without contending with
/// concurrent `register_batch` disk writes, fsyncs, or on-disk index reloads.
#[derive(Default)]
struct StoreBackedBlobIndex {
    entries: HashMap<[u8; 32], StoreBackedBlobRecord>,
    disk_stamp: Option<IndexDiskStamp>,
    checked_disk: bool,
}

pub(crate) type VerifiedStampUpdate = ([u8; 32], String, u64, ImmutableStatStamp);
type LoadedIndexEntries = (HashMap<[u8; 32], StoreBackedBlobRecord>, Option<IndexDiskStamp>);

struct IndexFileLock {
    file: fs::File,
}

impl IndexFileLock {
    fn acquire(state_dir: &Path) -> Result<Self, Error> {
        use fs2::FileExt as _;

        let lock_path = state_dir.join(STORE_BACKED_BLOBS_INDEX_LOCK_FILENAME);
        let mut open_opts = fs::OpenOptions::new();
        open_opts.create(true).read(true).write(true);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            open_opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = open_opts.open(&lock_path).map_err(|err| {
            Error::BlobService(format!("opening store-backed blob index lock '{}': {err}", lock_path.display()))
        })?;
        file.lock_exclusive().map_err(|err| {
            Error::BlobService(format!("locking store-backed blob index '{}': {err}", lock_path.display()))
        })?;
        Ok(Self { file })
    }
}

impl Drop for IndexFileLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

enum IndexActorCommand {
    RegisterBatch {
        batch: Vec<(B3Digest, StoreBackedBlobRecord)>,
        reply: std_mpsc::SyncSender<Result<usize, Error>>,
    },
    ReloadIfChanged {
        observed_stamp: Option<IndexDiskStamp>,
        reply: std_mpsc::SyncSender<io::Result<Arc<StoreBackedBlobIndex>>>,
    },
    BackfillStamps {
        stamps: Vec<VerifiedStampUpdate>,
        reply: tokio::sync::oneshot::Sender<()>,
    },
    FlushBackfill {
        reply: tokio::sync::oneshot::Sender<Result<(), Error>>,
    },
}

fn merge_backfilled_stamps_into(
    target: &mut HashMap<[u8; 32], StoreBackedBlobRecord>,
    source: &HashMap<[u8; 32], StoreBackedBlobRecord>,
) -> bool {
    let mut merged_any = false;
    for (key, in_mem) in source {
        if let Some(stamp) = in_mem.immutable_stat_stamp
            && let Some(target_entry) = target.get_mut(key)
            && target_entry.immutable_stat_stamp.is_none()
            && target_entry.relative_path == in_mem.relative_path
            && target_entry.size == in_mem.size
        {
            target_entry.immutable_stat_stamp = Some(stamp);
            merged_any = true;
        }
    }
    merged_any
}

fn run_index_writer_actor(
    state_dir: PathBuf,
    store_root: PathBuf,
    read_only: bool,
    snapshot_tx: watch::Sender<Arc<StoreBackedBlobIndex>>,
    snapshot_generation: Arc<AtomicU64>,
    cmd_rx: std_mpsc::Receiver<IndexActorCommand>,
) {
    let index_path = state_dir.join(STORE_BACKED_BLOBS_INDEX_FILENAME);
    let mut current = Arc::new(StoreBackedBlobIndex::default());
    let mut dirty_backfill = false;

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            IndexActorCommand::RegisterBatch { batch, reply } => {
                let result =
                    apply_register_batch(&state_dir, &store_root, &index_path, &current, dirty_backfill, &batch);
                match result {
                    Ok((newly_added, next_snapshot)) => {
                        let published = Arc::new(next_snapshot);
                        snapshot_tx.send_replace(Arc::clone(&published));
                        snapshot_generation.fetch_add(1, AtomicOrdering::Release);
                        current = published;
                        dirty_backfill = false;
                        let _ = reply.try_send(Ok(newly_added));
                    }
                    Err(err) => {
                        let _ = reply.try_send(Err(err));
                    }
                }
            }
            IndexActorCommand::ReloadIfChanged { observed_stamp, reply } => {
                if current.checked_disk && current.disk_stamp == observed_stamp {
                    let _ = reply.try_send(Ok(Arc::clone(&current)));
                    continue;
                }
                match load_index_from_disk(&index_path) {
                    Ok((mut entries, disk_stamp)) => {
                        let preserved_dirty = if !read_only && dirty_backfill {
                            merge_backfilled_stamps_into(&mut entries, &current.entries)
                        } else {
                            false
                        };
                        let published = Arc::new(StoreBackedBlobIndex {
                            entries,
                            disk_stamp,
                            checked_disk: true,
                        });
                        snapshot_tx.send_replace(Arc::clone(&published));
                        snapshot_generation.fetch_add(1, AtomicOrdering::Release);
                        current = Arc::clone(&published);
                        dirty_backfill = preserved_dirty;
                        let _ = reply.try_send(Ok(published));
                    }
                    Err(error) => {
                        let _ = reply.try_send(Err(io::Error::new(io::ErrorKind::InvalidData, error)));
                    }
                }
            }
            IndexActorCommand::BackfillStamps { stamps, reply } => {
                if !read_only
                    && current.checked_disk
                    && let Some(next_snapshot) = apply_backfill_stamps(&current, &stamps)
                {
                    let published = Arc::new(next_snapshot);
                    snapshot_tx.send_replace(Arc::clone(&published));
                    snapshot_generation.fetch_add(1, AtomicOrdering::Release);
                    current = published;
                    dirty_backfill = true;
                }
                let _ = reply.send(());
            }
            IndexActorCommand::FlushBackfill { reply } => {
                let result = if !read_only && dirty_backfill {
                    match flush_backfilled_stamps(&state_dir, &index_path, &current) {
                        Ok(next_snapshot) => {
                            let published = Arc::new(next_snapshot);
                            snapshot_tx.send_replace(Arc::clone(&published));
                            snapshot_generation.fetch_add(1, AtomicOrdering::Release);
                            current = published;
                            dirty_backfill = false;
                            Ok(())
                        }
                        Err(err) => Err(err),
                    }
                } else {
                    Ok(())
                };
                let _ = reply.send(result);
            }
        }
    }

    if !read_only && dirty_backfill {
        let _ = flush_backfilled_stamps(&state_dir, &index_path, &current);
    }
}

fn apply_backfill_stamps(
    current: &StoreBackedBlobIndex,
    stamps: &[VerifiedStampUpdate],
) -> Option<StoreBackedBlobIndex> {
    let mut staged = current.entries.clone();
    let mut updated = false;
    for (digest_key, relative_path, size, stamp) in stamps {
        if let Some(entry) = staged.get_mut(digest_key)
            && entry.immutable_stat_stamp.is_none()
            && entry.relative_path == *relative_path
            && entry.size == *size
        {
            entry.immutable_stat_stamp = Some(*stamp);
            updated = true;
        }
    }
    if !updated {
        return None;
    }
    Some(StoreBackedBlobIndex {
        entries: staged,
        disk_stamp: current.disk_stamp,
        checked_disk: current.checked_disk,
    })
}

fn flush_backfilled_stamps(
    state_dir: &Path,
    index_path: &Path,
    current: &StoreBackedBlobIndex,
) -> Result<StoreBackedBlobIndex, Error> {
    let _lock = IndexFileLock::acquire(state_dir)?;
    let (mut disk_entries, disk_stamp) = load_index_from_disk(index_path)?;
    let merged_any = merge_backfilled_stamps_into(&mut disk_entries, &current.entries);
    let final_stamp = if merged_any {
        persist_index_atomically(state_dir, index_path, &disk_entries)?
    } else {
        disk_stamp
    };
    Ok(StoreBackedBlobIndex {
        entries: disk_entries,
        disk_stamp: final_stamp,
        checked_disk: true,
    })
}

fn apply_register_batch(
    state_dir: &Path,
    store_root: &Path,
    index_path: &Path,
    current: &StoreBackedBlobIndex,
    dirty_backfill: bool,
    batch: &[(B3Digest, StoreBackedBlobRecord)],
) -> Result<(usize, StoreBackedBlobIndex), Error> {
    let _lock = IndexFileLock::acquire(state_dir)?;
    // Always load the authoritative on-disk index under the advisory lock so
    // concurrent processes never lose updates across read-modify-write cycles.
    let (mut staged, _) = load_index_from_disk(index_path)?;
    if dirty_backfill {
        let _ = merge_backfilled_stamps_into(&mut staged, &current.entries);
    }

    let canonical_store_root = fs::canonicalize(store_root).ok();
    let mut newly_added: usize = 0;
    for (digest, record) in batch {
        let key: [u8; 32] = digest
            .as_slice()
            .try_into()
            .map_err(|_| Error::BlobService("store-backed blob digest did not have 32 bytes".to_string()))?;
        if let Some(existing) = staged.get_mut(&key) {
            if existing.size != record.size {
                return Err(Error::BlobService(format!(
                    "store-backed blob size conflict for {}: existing={} bytes ({}), new={} bytes ({})",
                    digest, existing.size, existing.relative_path, record.size, record.relative_path
                )));
            }
            let existing_live = canonical_store_root
                .as_deref()
                .and_then(|root| resolve_verified_file_with_root(root, existing).ok().flatten());
            if existing_live.is_some() {
                if existing.immutable_stat_stamp.is_none()
                    && existing.relative_path == record.relative_path
                    && record.immutable_stat_stamp.is_some()
                {
                    existing.immutable_stat_stamp = record.immutable_stat_stamp;
                }
            } else {
                *existing = record.clone();
            }
        } else {
            if staged.len() >= MAX_STORE_BACKED_INDEX_ENTRIES {
                return Err(Error::BlobService(format!(
                    "store-backed blob index exceeds limit {MAX_STORE_BACKED_INDEX_ENTRIES}"
                )));
            }
            staged.insert(key, record.clone());
            newly_added = newly_added.saturating_add(1);
        }
    }

    let new_stamp = persist_index_atomically(state_dir, index_path, &staged)?;
    Ok((newly_added, StoreBackedBlobIndex {
        entries: staged,
        disk_stamp: new_stamp,
        checked_disk: true,
    }))
}

/// `BlobService` adapter that serves zero-copy adopted file blobs directly from
/// `<store-prefix>` while delegating normal blob writes and hits to `inner`.
///
/// Hot reads (`has`, `chunks`, `open_read`) load an immutable RCU snapshot
/// (`Arc<StoreBackedBlobIndex>`) published by a single-owner writer actor, so
/// concurrent FUSE and builder readers never stall behind `register_batch`
/// fsyncs or disk reloads.
pub struct StoreBackedBlobService {
    inner: Arc<dyn BlobService>,
    state_dir: PathBuf,
    store_root: PathBuf,
    read_only: bool,
    snapshot_rx: watch::Receiver<Arc<StoreBackedBlobIndex>>,
    snapshot_generation: Arc<AtomicU64>,
    actor_tx: Option<std_mpsc::SyncSender<IndexActorCommand>>,
    actor_thread: Option<thread::JoinHandle<()>>,
}

impl std::fmt::Debug for StoreBackedBlobService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreBackedBlobService")
            .field("state_dir", &self.state_dir)
            .field("store_root", &self.store_root)
            .field("read_only", &self.read_only)
            .field("snapshot_generation", &self.snapshot_generation())
            .finish_non_exhaustive()
    }
}

impl Drop for StoreBackedBlobService {
    fn drop(&mut self) {
        // Detach the background writer actor instead of calling `join()` so
        // dropping a `StoreBackedBlobService` on a Tokio worker thread never
        // blocks on best-effort backfill flock/fsync I/O. (`register_batch` is
        // already durable before returning via its reply channel.)
        self.actor_tx.take();
        let _ = self.actor_thread.take();
    }
}

impl StoreBackedBlobService {
    /// Wrap `inner` with store-backed read-back rooted at `store_root` and
    /// indexed under `state_dir/store-backed-blobs.index`.
    pub fn new(inner: Arc<dyn BlobService>, state_dir: PathBuf, store_root: PathBuf, read_only: bool) -> Self {
        let (snapshot_tx, snapshot_rx) = watch::channel(Arc::new(StoreBackedBlobIndex::default()));
        let snapshot_generation = Arc::new(AtomicU64::new(0));
        let (actor_tx, actor_rx) = std_mpsc::sync_channel(INDEX_ACTOR_CHANNEL_CAPACITY);

        let actor_state_dir = state_dir.clone();
        let actor_store_root = store_root.clone();
        let actor_generation = Arc::clone(&snapshot_generation);
        let actor_thread = thread::Builder::new()
            .name("crunch-blob-index".to_string())
            .spawn(move || {
                run_index_writer_actor(
                    actor_state_dir,
                    actor_store_root,
                    read_only,
                    snapshot_tx,
                    actor_generation,
                    actor_rx,
                );
            })
            .expect("spawn store-backed blob index writer actor");

        Self {
            inner,
            state_dir,
            store_root,
            read_only,
            snapshot_rx,
            snapshot_generation,
            actor_tx: Some(actor_tx),
            actor_thread: Some(actor_thread),
        }
    }

    fn index_path(&self) -> PathBuf {
        self.state_dir.join(STORE_BACKED_BLOBS_INDEX_FILENAME)
    }

    fn load_snapshot(&self) -> Arc<StoreBackedBlobIndex> {
        Arc::clone(&*self.snapshot_rx.borrow())
    }

    /// Monotonic generation counter incremented on each published RCU index snapshot.
    pub fn snapshot_generation(&self) -> u64 {
        self.snapshot_generation.load(AtomicOrdering::Acquire)
    }

    /// Atomically persist a batch of `(digest, StoreBackedBlobRecord)` mappings
    /// into `<state_dir>/store-backed-blobs.index` and make them immediately
    /// visible to this handle.
    ///
    /// Returns the number of newly inserted distinct digests.
    pub fn register_batch(&self, batch: &[(B3Digest, StoreBackedBlobRecord)]) -> Result<usize, Error> {
        if self.read_only {
            return Err(Error::BlobService(
                "cannot register store-backed blobs in a read-only store layer".to_string(),
            ));
        }
        if batch.is_empty() {
            return Ok(0);
        }

        // Pre-validate every record before touching the writer actor or disk (fail-closed).
        for (_, record) in batch {
            validate_store_backed_relative_path(&record.relative_path)?;
        }

        let Some(tx) = &self.actor_tx else {
            return Err(Error::BlobService("store-backed blob index writer actor stopped".to_string()));
        };
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        tx.send(IndexActorCommand::RegisterBatch {
            batch: batch.to_vec(),
            reply: reply_tx,
        })
        .map_err(|_| Error::BlobService("store-backed blob index writer actor stopped".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| Error::BlobService("store-backed blob index writer actor dropped reply".to_string()))?
    }

    fn observe_index_stamp(&self) -> io::Result<Option<IndexDiskStamp>> {
        let index_path = self.index_path();
        match fs::symlink_metadata(&index_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("store-backed blob index '{}' is not a regular file", index_path.display()),
                    ));
                }
                Ok(Some(IndexDiskStamp::from_metadata(&meta)))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn reload_entry_if_disk_changed(&self, key: &[u8; 32]) -> io::Result<Option<StoreBackedBlobRecord>> {
        let observed_stamp = self.observe_index_stamp()?;
        // Lock-free fast path: if the current RCU snapshot already checked disk at this
        // exact inode/size/mtime stamp, serve the lookup without messaging the writer actor.
        let current = self.load_snapshot();
        if current.checked_disk && current.disk_stamp == observed_stamp {
            return Ok(current.entries.get(key).cloned());
        }

        let Some(tx) = &self.actor_tx else {
            return Err(io::Error::other("store-backed blob index writer actor stopped"));
        };
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        tx.send(IndexActorCommand::ReloadIfChanged {
            observed_stamp,
            reply: reply_tx,
        })
        .map_err(|_| io::Error::other("store-backed blob index writer actor stopped"))?;
        let refreshed = reply_rx
            .recv()
            .map_err(|_| io::Error::other("store-backed blob index writer actor dropped reply"))??;
        Ok(refreshed.entries.get(key).cloned())
    }

    fn lookup_entry(&self, digest: &B3Digest) -> io::Result<Option<StoreBackedBlobRecord>> {
        let key: [u8; 32] = digest
            .as_slice()
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid BLAKE3 digest length"))?;

        // Hot path: load immutable RCU snapshot and search outside any writer contention.
        let snapshot = self.load_snapshot();
        if snapshot.checked_disk
            && let Some(entry) = snapshot.entries.get(&key)
        {
            return Ok(Some(entry.clone()));
        }

        // Miss or first load: check whether the on-disk index exists or changed since last load.
        self.reload_entry_if_disk_changed(&key)
    }

    /// Resolve a `StoreBackedBlobRecord` to a verified on-disk regular file and its
    /// `symlink_metadata` strictly contained inside the canonical `store_root`.
    fn resolve_verified_file_with_metadata(
        &self,
        record: &StoreBackedBlobRecord,
    ) -> io::Result<Option<(PathBuf, fs::Metadata)>> {
        resolve_verified_file_with_metadata_under(&self.store_root, record)
    }

    fn resolve_digest_entry(&self, digest: &B3Digest) -> io::Result<Option<(PathBuf, StoreBackedBlobRecord)>> {
        let Some(entry) = self.lookup_entry(digest)? else {
            return Ok(None);
        };
        if let Some((path, _)) = self.resolve_verified_file_with_metadata(&entry)? {
            return Ok(Some((path, entry)));
        }
        // Cached backing path disappeared (e.g. nix-collect-garbage) or mutated;
        // check if another writer refreshed the on-disk index to a live path.
        let key: [u8; 32] = digest
            .as_slice()
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid BLAKE3 digest length"))?;
        let Some(refreshed) = self.reload_entry_if_disk_changed(&key)? else {
            return Ok(None);
        };
        if refreshed == entry {
            return Ok(None);
        }
        let Some((path, _)) = self.resolve_verified_file_with_metadata(&refreshed)? else {
            return Ok(None);
        };
        Ok(Some((path, refreshed)))
    }

    /// Fast tamper-evident completeness check for strictly read-only store-backed blobs.
    ///
    /// Returns:
    /// - `Ok(FastStatCheck::MustFullVerify)` if `self.inner` (`<state_dir>/blobs`) contains
    ///   `digest` (shadowing any store-backed file), OR if `digest` is indexed in this layer and
    ///   `MANTLE_FORCE_FULL_BLOB_REHASH` is set or the backing file's `ImmutableStatStamp` is
    ///   missing/invalidated/tampered/deleted.
    /// - `Ok(FastStatCheck::NotInLayer)` if `digest` is neither in `self.inner` nor in this layer's
    ///   store-backed index (callers may check the next base layer).
    /// - `Ok(FastStatCheck::Hit)` **ONLY** when `digest` is not shadowed by `self.inner`,
    ///   `MANTLE_FORCE_FULL_BLOB_REHASH` is unset, an indexed record exists with a recorded
    ///   `ImmutableStatStamp` and matching `declared_size`, and the backing regular read-only
    ///   (`mode & 0o222 == 0`) file matches `(dev, ino, mtime, ctime)` and `len == declared_size`
    ///   100%.
    pub async fn verify_immutable_blob_stat_fast(
        &self,
        digest: &B3Digest,
        declared_size: u64,
    ) -> io::Result<FastStatCheck> {
        if self.inner.has(digest).await? {
            return Ok(FastStatCheck::MustFullVerify);
        }
        let Some(entry) = self.lookup_entry(digest)? else {
            return Ok(FastStatCheck::NotInLayer);
        };
        if force_full_blob_rehash_enabled() {
            return Ok(FastStatCheck::MustFullVerify);
        }
        if self.entry_matches_immutable_stamp(&entry, declared_size)? {
            return Ok(FastStatCheck::Hit);
        }
        let key: [u8; 32] = digest
            .as_slice()
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid BLAKE3 digest length"))?;
        let Some(refreshed) = self.reload_entry_if_disk_changed(&key)? else {
            return Ok(FastStatCheck::MustFullVerify);
        };
        if refreshed != entry && self.entry_matches_immutable_stamp(&refreshed, declared_size)? {
            return Ok(FastStatCheck::Hit);
        }
        Ok(FastStatCheck::MustFullVerify)
    }

    fn entry_matches_immutable_stamp(&self, entry: &StoreBackedBlobRecord, declared_size: u64) -> io::Result<bool> {
        let Some(recorded_stamp) = entry.immutable_stat_stamp else {
            return Ok(false);
        };
        if entry.size != declared_size {
            return Ok(false);
        }
        let Some((_path, meta)) = self.resolve_verified_file_with_metadata(entry)? else {
            return Ok(false);
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() != declared_size {
            return Ok(false);
        }
        Ok(ImmutableStatStamp::from_readonly_regular_metadata(&meta) == Some(recorded_stamp))
    }

    /// Stream-verify a store-backed blob directly from a single `O_NOFOLLOW` file
    /// descriptor, capturing `pre_fstat` and `post_fstat` on that same fd for
    /// TOCTOU-free immutable stat-stamp backfill.
    ///
    /// Returns:
    /// - `Ok(None)` if `self.inner` contains `digest` (caller should verify via the general
    ///   `BlobService` path).
    /// - `Ok(Some((false, None)))` if the backing file is missing, tampered, or fails BLAKE3 /
    ///   declared-size / recorded-stamp verification.
    /// - `Ok(Some((true, maybe_stamp)))` if full streaming BLAKE3 verification succeeded, with an
    ///   optional fd-verified backfill stamp when the entry was unstamped and satisfies the
    ///   racy-git age guard.
    pub(crate) async fn verify_store_backed_file_and_capture_stamp(
        &self,
        digest: &B3Digest,
        declared_size: u64,
        now: SystemTime,
    ) -> Result<Option<(bool, Option<VerifiedStampUpdate>)>, Error> {
        use tokio::io::AsyncReadExt as _;

        if self
            .inner
            .has(digest)
            .await
            .map_err(|e| Error::BlobService(format!("completeness inner blob check: {e}")))?
        {
            return Ok(None);
        }
        let Some((path, entry)) = self
            .resolve_digest_entry(digest)
            .map_err(|e| Error::BlobService(format!("completeness store-backed resolve: {e}")))?
        else {
            return Ok(Some((false, None)));
        };
        if entry.size != declared_size {
            return Ok(Some((false, None)));
        }

        let mut open_opts = tokio::fs::OpenOptions::new();
        open_opts.read(true);
        #[cfg(target_os = "linux")]
        open_opts.custom_flags(libc::O_NOFOLLOW);
        let mut file = match open_opts.open(&path).await {
            Ok(file) => file,
            Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                return Ok(Some((false, None)));
            }
            #[cfg(target_os = "linux")]
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => return Ok(Some((false, None))),
            Err(err) => {
                return Err(Error::BlobService(format!("completeness store-backed open: {err}")));
            }
        };

        let pre_fstat = file
            .metadata()
            .await
            .map_err(|e| Error::BlobService(format!("completeness store-backed pre-fstat: {e}")))?;
        if !pre_fstat.is_file() || pre_fstat.len() != declared_size {
            return Ok(Some((false, None)));
        }
        if let Some(recorded_stamp) = entry.immutable_stat_stamp
            && ImmutableStatStamp::from_readonly_regular_metadata(&pre_fstat) != Some(recorded_stamp)
        {
            return Ok(Some((false, None)));
        }

        let mut buffer = vec![0u8; BLOB_VERIFY_READ_BUFFER_BYTES];
        let mut total_size_bytes = 0u64;
        let mut hasher = blake3::Hasher::new();
        let mut reached_eof = false;
        for _read_index in 0..=declared_size {
            let read_byte_count = file
                .read(&mut buffer)
                .await
                .map_err(|e| Error::BlobService(format!("completeness store-backed read: {e}")))?;
            if read_byte_count == 0 {
                reached_eof = true;
                break;
            }
            hasher.update(&buffer[..read_byte_count]);
            let read_byte_count = u64::try_from(read_byte_count)
                .map_err(|_| Error::BlobService("completeness store-backed read size overflow".to_string()))?;
            total_size_bytes = total_size_bytes
                .checked_add(read_byte_count)
                .ok_or_else(|| Error::BlobService("completeness store-backed size overflow".to_string()))?;
            if total_size_bytes > declared_size {
                return Ok(Some((false, None)));
            }
        }
        if !reached_eof || total_size_bytes != declared_size {
            return Ok(Some((false, None)));
        }
        let observed_digest = B3Digest::from(hasher.finalize().as_bytes());
        if observed_digest != *digest {
            return Ok(Some((false, None)));
        }

        let post_fstat = file
            .metadata()
            .await
            .map_err(|e| Error::BlobService(format!("completeness store-backed post-fstat: {e}")))?;
        let backfill = if !self.read_only
            && entry.immutable_stat_stamp.is_none()
            && !force_full_blob_rehash_enabled()
            && let Some(stamp) = ImmutableStatStamp::from_verified_fd_pair(&pre_fstat, &post_fstat, now)
        {
            let digest_key: [u8; 32] = digest
                .as_slice()
                .try_into()
                .map_err(|_| Error::BlobService("completeness store-backed invalid digest length".to_string()))?;
            Some((digest_key, entry.relative_path, declared_size, stamp))
        } else {
            None
        };
        Ok(Some((true, backfill)))
    }

    /// Record immutable stat stamps newly verified by full streaming BLAKE3 checks.
    pub(crate) async fn record_verified_immutable_stamps(&self, stamps: Vec<VerifiedStampUpdate>) {
        if self.read_only || stamps.is_empty() {
            return;
        }
        let Some(tx) = &self.actor_tx else {
            return;
        };
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if tx
            .send(IndexActorCommand::BackfillStamps {
                stamps,
                reply: reply_tx,
            })
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    /// Asynchronously flush any pending in-memory backfilled `ImmutableStatStamp`
    /// entries to `<state_dir>/store-backed-blobs.index` under the advisory index lock.
    pub async fn flush_backfill(&self) -> Result<(), Error> {
        if self.read_only {
            return Ok(());
        }
        let Some(tx) = &self.actor_tx else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(IndexActorCommand::FlushBackfill { reply: reply_tx })
            .map_err(|_| Error::BlobService("store-backed blob index writer actor stopped".to_string()))?;
        reply_rx
            .await
            .map_err(|_| Error::BlobService("store-backed blob index writer actor dropped reply".to_string()))?
    }
}

fn resolve_verified_file_with_metadata_under(
    store_root: &Path,
    record: &StoreBackedBlobRecord,
) -> io::Result<Option<(PathBuf, fs::Metadata)>> {
    let canonical_store_root = match fs::canonicalize(store_root) {
        Ok(root) => root,
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    resolve_verified_file_with_root(&canonical_store_root, record)
}

fn resolve_verified_file_with_root(
    canonical_store_root: &Path,
    record: &StoreBackedBlobRecord,
) -> io::Result<Option<(PathBuf, fs::Metadata)>> {
    if validate_store_backed_relative_path(&record.relative_path).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupt store-backed blob relative path '{}'", record.relative_path),
        ));
    }
    let segments: Vec<&str> = record.relative_path.split('/').collect();
    let mut current = canonical_store_root.to_path_buf();
    let mut leaf_meta: Option<fs::Metadata> = None;
    for (idx, segment) in segments.iter().enumerate() {
        current.push(segment);
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let is_leaf = idx + 1 == segments.len();
        if is_leaf {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() != record.size {
                return Ok(None);
            }
            leaf_meta = Some(meta);
        } else if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Ok(None);
        }
    }
    let Some(meta) = leaf_meta else {
        return Ok(None);
    };
    let canonical_file = match fs::canonicalize(&current) {
        Ok(path) => path,
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    if !canonical_file.starts_with(canonical_store_root)
        || canonical_file == canonical_store_root
        || canonical_file != current
    {
        return Ok(None);
    }
    Ok(Some((canonical_file, meta)))
}

#[async_trait]
impl BlobService for StoreBackedBlobService {
    async fn has(&self, digest: &B3Digest) -> io::Result<bool> {
        if self.inner.has(digest).await? {
            return Ok(true);
        }
        Ok(self.resolve_digest_entry(digest)?.is_some())
    }

    async fn open_read(&self, digest: &B3Digest) -> io::Result<Option<Box<dyn BlobReader>>> {
        if let Some(reader) = self.inner.open_read(digest).await? {
            return Ok(Some(reader));
        }
        let Some((path, entry)) = self.resolve_digest_entry(digest)? else {
            return Ok(None);
        };
        let mut open_opts = tokio::fs::OpenOptions::new();
        open_opts.read(true);
        #[cfg(target_os = "linux")]
        open_opts.custom_flags(libc::O_NOFOLLOW);
        let file = match open_opts.open(&path).await {
            Ok(file) => file,
            Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            #[cfg(target_os = "linux")]
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
            Err(err) => return Err(err),
        };
        let meta = file.metadata().await?;
        if !meta.is_file() || meta.len() != entry.size {
            return Ok(None);
        }
        if let Some(recorded_stamp) = entry.immutable_stat_stamp
            && ImmutableStatStamp::from_readonly_regular_metadata(&meta) != Some(recorded_stamp)
        {
            return Ok(None);
        }
        Ok(Some(Box::new(file) as Box<dyn BlobReader>))
    }

    async fn open_read_with_layer(&self, digest: &B3Digest) -> io::Result<Option<LayeredRead<Box<dyn BlobReader>>>> {
        if let Some(layered) = self.inner.open_read_with_layer(digest).await? {
            return Ok(Some(layered));
        }
        Ok(self.open_read(digest).await?.map(LayeredRead::local))
    }

    async fn open_write(&self) -> Box<dyn BlobWriter> {
        self.inner.open_write().await
    }

    async fn chunks(&self, digest: &B3Digest) -> io::Result<Option<Vec<ChunkMeta>>> {
        if let Some(chunks) = self.inner.chunks(digest).await? {
            return Ok(Some(chunks));
        }
        if self.resolve_digest_entry(digest)?.is_some() {
            // Unchunked single blob backed directly by the immutable file on disk.
            return Ok(Some(Vec::new()));
        }
        Ok(None)
    }

    async fn chunks_with_layer(&self, digest: &B3Digest) -> io::Result<Option<LayeredRead<Vec<ChunkMeta>>>> {
        if let Some(layered) = self.inner.chunks_with_layer(digest).await? {
            return Ok(Some(layered));
        }
        Ok(self.chunks(digest).await?.map(LayeredRead::local))
    }
}

/// Validate a slash-separated relative path stored inside `store-backed-blobs.index`.
///
/// Rejects empty strings, leading/trailing slashes, NUL bytes, Windows-style
/// traversal tokens (`..\`, `\..`), backslashes on non-Unix platforms, and
/// any path component other than `Component::Normal` (so `.`, `..`, root, and
/// drive prefixes are impossible). On Unix, literal backslashes inside a normal
/// filename segment (such as systemd escaped unit names like
/// `system-systemd\x2dmute\x2dconsole.slice`) are accepted.
pub fn validate_store_backed_relative_path(relative_path: &str) -> Result<(), Error> {
    if relative_path.is_empty() {
        return Err(Error::BlobService("store-backed blob relative path must not be empty".to_string()));
    }
    if relative_path.len() > MAX_RELATIVE_PATH_BYTES {
        return Err(Error::BlobService(format!(
            "store-backed blob relative path length {} exceeds limit {MAX_RELATIVE_PATH_BYTES}",
            relative_path.len()
        )));
    }
    let has_forbidden_backslash = if cfg!(unix) {
        relative_path.contains("..\\") || relative_path.contains("\\..")
    } else {
        relative_path.contains('\\')
    };
    if relative_path.starts_with('/')
        || relative_path.ends_with('/')
        || relative_path.contains('\0')
        || has_forbidden_backslash
        || relative_path.contains("//")
    {
        return Err(Error::BlobService(format!("invalid store-backed blob relative path '{relative_path}'")));
    }
    let mut component_count: usize = 0;
    for segment in relative_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(Error::BlobService(format!(
                "store-backed blob relative path '{relative_path}' contains forbidden segment '{segment}'"
            )));
        }
        component_count = component_count.saturating_add(1);
    }
    for component in Path::new(relative_path).components() {
        match component {
            Component::Normal(part) if !part.is_empty() => {}
            _ => {
                return Err(Error::BlobService(format!(
                    "store-backed blob relative path '{relative_path}' contains non-normal component"
                )));
            }
        }
    }
    if component_count == 0 {
        return Err(Error::BlobService("store-backed blob relative path has no components".to_string()));
    }
    Ok(())
}

/// Convert a verified file path under `canonical_store_root` into a canonical
/// slash-separated relative path string validated by `validate_store_backed_relative_path`.
pub(crate) fn store_backed_relative_path(canonical_store_root: &Path, file_path: &Path) -> Result<String, Error> {
    assert!(canonical_store_root.is_absolute(), "canonical store root must be absolute");
    let stripped = file_path.strip_prefix(canonical_store_root).map_err(|_| {
        Error::Store(format!(
            "zero-copy adopted file '{}' escaped canonical store root '{}'",
            file_path.display(),
            canonical_store_root.display()
        ))
    })?;
    let mut segments = Vec::new();
    for component in stripped.components() {
        match component {
            Component::Normal(seg) => {
                let seg_str = seg.to_str().ok_or_else(|| {
                    Error::Store(format!(
                        "zero-copy adopted file '{}' contains non-UTF-8 path component",
                        file_path.display()
                    ))
                })?;
                segments.push(seg_str);
            }
            _ => {
                return Err(Error::Store(format!(
                    "zero-copy adopted file '{}' contains invalid relative path component",
                    file_path.display()
                )));
            }
        }
    }
    let relative = segments.join("/");
    validate_store_backed_relative_path(&relative)?;
    Ok(relative)
}

fn load_index_from_disk(index_path: &Path) -> Result<LoadedIndexEntries, Error> {
    use std::io::Read as _;

    #[cfg(not(target_os = "linux"))]
    {
        match fs::symlink_metadata(index_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(Error::BlobService(format!(
                        "store-backed blob index '{}' must be a regular file",
                        index_path.display()
                    )));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((HashMap::new(), None)),
            Err(err) => {
                return Err(Error::BlobService(format!(
                    "inspecting store-backed blob index '{}': {err}",
                    index_path.display()
                )));
            }
        }
    }

    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match open_opts.open(index_path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((HashMap::new(), None)),
        #[cfg(target_os = "linux")]
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(Error::BlobService(format!(
                "store-backed blob index '{}' must not be a symlink",
                index_path.display()
            )));
        }
        Err(err) => {
            return Err(Error::BlobService(format!(
                "opening store-backed blob index '{}': {err}",
                index_path.display()
            )));
        }
    };
    let meta = file.metadata().map_err(|err| {
        Error::BlobService(format!("inspecting store-backed blob index '{}': {err}", index_path.display()))
    })?;
    if !meta.file_type().is_file() {
        return Err(Error::BlobService(format!(
            "store-backed blob index '{}' must be a regular file",
            index_path.display()
        )));
    }
    if meta.len() > MAX_STORE_BACKED_INDEX_BYTES {
        return Err(Error::BlobService(format!(
            "store-backed blob index '{}' size {} exceeds limit {MAX_STORE_BACKED_INDEX_BYTES}",
            index_path.display(),
            meta.len()
        )));
    }
    let initial_cap = usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024);
    let mut bytes = Vec::with_capacity(initial_cap);
    file.take(MAX_STORE_BACKED_INDEX_BYTES.saturating_add(1)).read_to_end(&mut bytes).map_err(|err| {
        Error::BlobService(format!("reading store-backed blob index '{}': {err}", index_path.display()))
    })?;
    let observed_len = u64::try_from(bytes.len())
        .map_err(|_| Error::BlobService("store-backed blob index length overflowed u64".to_string()))?;
    if observed_len > MAX_STORE_BACKED_INDEX_BYTES {
        return Err(Error::BlobService(format!(
            "store-backed blob index '{}' size {observed_len} exceeds limit {MAX_STORE_BACKED_INDEX_BYTES}",
            index_path.display()
        )));
    }
    if bytes.len() < INDEX_HEADER_BYTES || &bytes[..12] != INDEX_MAGIC {
        return Err(Error::BlobService(format!(
            "corrupt store-backed blob index '{}': invalid magic header",
            index_path.display()
        )));
    }
    let version = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let payload = &bytes[INDEX_HEADER_BYTES..];
    let decoded = decode_disk_index_entries(index_path, version, payload)?;
    let stamp = Some(IndexDiskStamp::from_metadata(&meta));
    Ok((decoded, stamp))
}

fn decode_disk_index_entries(
    index_path: &Path,
    version: u32,
    payload: &[u8],
) -> Result<HashMap<[u8; 32], StoreBackedBlobRecord>, Error> {
    let (entries, remainder): (Vec<DiskIndexEntryV2>, &[u8]) = match version {
        INDEX_VERSION_V1 => {
            let (v1_entries, rest): (Vec<DiskIndexEntryV1>, &[u8]) =
                postcard::take_from_bytes(payload).map_err(|err| {
                    Error::BlobService(format!("decoding v1 store-backed blob index '{}': {err}", index_path.display()))
                })?;
            let mapped = v1_entries
                .into_iter()
                .map(|entry| DiskIndexEntryV2 {
                    digest: entry.digest,
                    relative_path: entry.relative_path,
                    size: entry.size,
                    immutable_stat_stamp: None,
                })
                .collect();
            (mapped, rest)
        }
        INDEX_VERSION_V2 => postcard::take_from_bytes(payload).map_err(|err| {
            Error::BlobService(format!("decoding store-backed blob index '{}': {err}", index_path.display()))
        })?,
        _ => {
            return Err(Error::BlobService(format!(
                "unsupported store-backed blob index '{}' version {version} (expected {INDEX_VERSION_V1} or {INDEX_VERSION_V2})",
                index_path.display()
            )));
        }
    };
    if !remainder.is_empty() {
        return Err(Error::BlobService(format!(
            "corrupt store-backed blob index '{}': {} trailing bytes after payload",
            index_path.display(),
            remainder.len()
        )));
    }
    if entries.len() > MAX_STORE_BACKED_INDEX_ENTRIES {
        return Err(Error::BlobService(format!(
            "store-backed blob index '{}' entry count {} exceeds limit {MAX_STORE_BACKED_INDEX_ENTRIES}",
            index_path.display(),
            entries.len()
        )));
    }
    let mut map = HashMap::with_capacity(entries.len());
    for entry in entries {
        validate_store_backed_relative_path(&entry.relative_path)?;
        let record = StoreBackedBlobRecord {
            relative_path: entry.relative_path,
            size: entry.size,
            immutable_stat_stamp: entry.immutable_stat_stamp,
        };
        if map.insert(entry.digest, record).is_some() {
            return Err(Error::BlobService(format!(
                "corrupt store-backed blob index '{}': duplicate digest entry {}",
                index_path.display(),
                B3Digest::from(&entry.digest)
            )));
        }
    }
    Ok(map)
}

fn persist_index_atomically(
    state_dir: &Path,
    index_path: &Path,
    entries: &HashMap<[u8; 32], StoreBackedBlobRecord>,
) -> Result<Option<IndexDiskStamp>, Error> {
    assert!(entries.len() <= MAX_STORE_BACKED_INDEX_ENTRIES);
    let mut sorted: Vec<DiskIndexEntryV2> = entries
        .iter()
        .map(|(digest, entry)| DiskIndexEntryV2 {
            digest: *digest,
            relative_path: entry.relative_path.clone(),
            size: entry.size,
            immutable_stat_stamp: entry.immutable_stat_stamp,
        })
        .collect();
    sorted.sort_by_key(|entry| entry.digest);

    let payload = postcard::to_allocvec(&sorted)
        .map_err(|err| Error::BlobService(format!("serializing store-backed blob index: {err}")))?;
    let total_len = u64::try_from(INDEX_HEADER_BYTES.saturating_add(payload.len()))
        .map_err(|_| Error::BlobService("store-backed blob index length overflowed u64".to_string()))?;
    if total_len > MAX_STORE_BACKED_INDEX_BYTES {
        return Err(Error::BlobService(format!(
            "serialized store-backed blob index size {total_len} exceeds limit {MAX_STORE_BACKED_INDEX_BYTES}"
        )));
    }

    let mut temp = tempfile::NamedTempFile::new_in(state_dir).map_err(|err| {
        Error::BlobService(format!("creating temp store-backed blob index in '{}': {err}", state_dir.display()))
    })?;
    {
        use std::io::Write as _;
        let file = temp.as_file_mut();
        file.write_all(INDEX_MAGIC)
            .and_then(|()| file.write_all(&INDEX_VERSION_V2.to_le_bytes()))
            .and_then(|()| file.write_all(&payload))
            .and_then(|()| file.sync_all())
            .map_err(|err| Error::BlobService(format!("writing temp store-backed blob index: {err}")))?;
    }
    temp.persist(index_path).map_err(|err| {
        Error::BlobService(format!(
            "atomically persisting store-backed blob index '{}': {}",
            index_path.display(),
            err.error
        ))
    })?;
    fs::File::open(state_dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|err| Error::BlobService(format!("fsyncing state dir '{}': {err}", state_dir.display())))?;

    let meta = fs::symlink_metadata(index_path).map_err(|err| {
        Error::BlobService(format!("stat persisted store-backed blob index '{}': {err}", index_path.display()))
    })?;
    Ok(Some(IndexDiskStamp::from_metadata(&meta)))
}

#[cfg(test)]
mod tests {
    use snix_castore::blobservice::MemoryBlobService;
    use tokio::io::AsyncReadExt as _;
    use tokio::io::AsyncWriteExt as _;

    use super::*;

    #[tokio::test]
    async fn zero_copy_index_serves_reads_across_reopen_without_touching_inner_blobs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        let entry_dir = store_root.join("00000000000000000000000000000001-demo/bin");
        fs::create_dir_all(&entry_dir).expect("mkdir entry");
        let payload = b"#!/bin/sh\necho zero-copy-hello\n";
        let file_path = entry_dir.join("tool");
        fs::write(&file_path, payload).expect("write tool");
        let digest = B3Digest::from(blake3::hash(payload).as_bytes());

        let inner = Arc::new(MemoryBlobService::default());
        let svc = StoreBackedBlobService::new(inner.clone(), state_dir.clone(), store_root.clone(), false);
        let added = svc
            .register_batch(&[(digest, StoreBackedBlobRecord {
                relative_path: "00000000000000000000000000000001-demo/bin/tool".to_string(),
                size: u64::try_from(payload.len()).expect("len"),
                immutable_stat_stamp: None,
            })])
            .expect("register batch");
        assert_eq!(added, 1);

        // Inner blob service received 0 blobs.
        assert!(!inner.has(&digest).await.expect("inner has"));
        // Wrapper serves has/chunks/open_read directly from store_root.
        assert!(svc.has(&digest).await.expect("svc has"));
        assert_eq!(svc.chunks(&digest).await.expect("svc chunks"), Some(Vec::new()));
        let mut reader = svc.open_read(&digest).await.expect("open_read").expect("reader present");
        let mut read_back = Vec::new();
        reader.read_to_end(&mut read_back).await.expect("read_to_end");
        assert_eq!(read_back, payload);

        // Reopen in a fresh service instance (simulating new process).
        let reopened = StoreBackedBlobService::new(Arc::new(MemoryBlobService::default()), state_dir, store_root, true);
        assert!(reopened.has(&digest).await.expect("reopened has"));
        let mut reopened_reader = reopened.open_read(&digest).await.expect("reopened open_read").expect("reader");
        let mut reopened_bytes = Vec::new();
        reopened_reader.read_to_end(&mut reopened_bytes).await.expect("reopened read");
        assert_eq!(reopened_bytes, payload);

        // Normal writes still go to inner blob service.
        let mut writer = svc.open_write().await;
        writer.write_all(b"written-normal-blob").await.expect("write");
        let written_digest = writer.close().await.expect("close");
        assert!(inner.has(&written_digest).await.expect("inner has written"));
    }

    #[tokio::test]
    async fn fails_closed_on_traversal_deleted_file_size_change_and_symlink_escape() {
        for bad in [
            "",
            "/",
            "/etc/passwd",
            "../secret",
            "a/../b",
            "a/./b",
            "a//b",
            "a\0b",
            "a/",
        ] {
            assert!(
                validate_store_backed_relative_path(bad).is_err(),
                "expected invalid relative path to be rejected: {bad:?}"
            );
        }
        #[cfg(not(windows))]
        assert!(
            validate_store_backed_relative_path(
                "6qqq5prql4952z0wfm5ymjfr7cx4ab7z-systemd-262/example/systemd/system/system-systemd\\x2dcryptsetup.slice"
            )
            .is_ok(),
            "POSIX systemd escaped unit filenames containing literal backslashes must be accepted"
        );

        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        fs::create_dir_all(&store_root).expect("mkdir store");
        let file_path = store_root.join("00000000000000000000000000000002-file");
        let payload = b"immutable-content";
        fs::write(&file_path, payload).expect("write file");
        let digest = B3Digest::from(blake3::hash(payload).as_bytes());

        let svc = StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir.clone(),
            store_root.clone(),
            false,
        );
        svc.register_batch(&[(digest, StoreBackedBlobRecord {
            relative_path: "00000000000000000000000000000002-file".to_string(),
            size: u64::try_from(payload.len()).expect("len"),
            immutable_stat_stamp: None,
        })])
        .expect("register");
        assert!(svc.has(&digest).await.expect("present"));

        // Size change -> fail closed (returns false / None).
        fs::write(&file_path, b"immutable-content-extended").expect("mutate size");
        assert!(!svc.has(&digest).await.expect("size mismatch must be absent"));
        assert!(svc.open_read(&digest).await.expect("open_read").is_none());

        // Replacement with symlink pointing outside store_root -> fail closed.
        let outside = temp.path().join("outside-secret");
        fs::write(&outside, payload).expect("write outside");
        fs::remove_file(&file_path).expect("remove file");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &file_path).expect("create symlink");
            assert!(!svc.has(&digest).await.expect("symlink replacement must fail closed"));
            assert!(svc.open_read(&digest).await.expect("open_read symlink").is_none());
            fs::remove_file(&file_path).expect("remove symlink");
        }

        // Deleted file -> fail closed.
        assert!(!svc.has(&digest).await.expect("deleted file must fail closed"));
        assert!(svc.open_read(&digest).await.expect("open_read deleted").is_none());
    }

    #[tokio::test]
    async fn corrupt_index_file_fails_closed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        fs::create_dir_all(&store_root).expect("mkdir store");
        fs::write(state_dir.join(STORE_BACKED_BLOBS_INDEX_FILENAME), b"BADMAGIC12345678").expect("write corrupt");

        let svc = StoreBackedBlobService::new(Arc::new(MemoryBlobService::default()), state_dir, store_root, true);
        let digest = B3Digest::from(blake3::hash(b"anything").as_bytes());
        assert!(svc.has(&digest).await.is_err(), "corrupt index must return io::Error fail-closed");
    }

    #[tokio::test]
    async fn gc_deleted_backing_file_returns_missing_and_refreshes_on_re_adoption() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        let old_pkg = store_root.join("0000000000000000000000000000000a-oldpkg");
        let old_bin = old_pkg.join("bin");
        fs::create_dir_all(&old_bin).expect("mkdir old bin");
        let payload = b"gc-resilient-store-backed-blob";
        let old_file = old_bin.join("tool");
        fs::write(&old_file, payload).expect("write old file");
        let digest = B3Digest::from(blake3::hash(payload).as_bytes());

        let reader_svc = StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir.clone(),
            store_root.clone(),
            true,
        );
        let writer_svc = StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir.clone(),
            store_root.clone(),
            false,
        );
        writer_svc
            .register_batch(&[(digest.clone(), StoreBackedBlobRecord {
                relative_path: "0000000000000000000000000000000a-oldpkg/bin/tool".to_string(),
                size: u64::try_from(payload.len()).expect("len"),
                immutable_stat_stamp: None,
            })])
            .expect("register old");

        // Warm reader's in-memory cache.
        assert!(reader_svc.has(&digest).await.expect("warm has"));
        assert_eq!(reader_svc.chunks(&digest).await.expect("warm chunks"), Some(Vec::new()));

        // Simulate nix-collect-garbage deleting the entire backing store path.
        fs::remove_dir_all(&old_pkg).expect("gc remove old_pkg");
        assert!(!reader_svc.has(&digest).await.expect("gc has must return false"));
        assert!(reader_svc.chunks(&digest).await.expect("gc chunks must return None").is_none());
        assert!(reader_svc.open_read(&digest).await.expect("gc open_read must return None").is_none());

        // Intermediate directory replaced with a regular file (ENOTDIR) -> cleanly returns false/None.
        fs::write(&old_pkg, b"not-a-dir").expect("replace dir with file");
        assert!(!reader_svc.has(&digest).await.expect("enotdir has must return false"));
        assert!(reader_svc.open_read(&digest).await.expect("enotdir open_read must return None").is_none());
        fs::remove_file(&old_pkg).expect("remove blocker file");

        // Intermediate directory replaced with a symlink (even pointing inside store_root) -> fail closed.
        let new_pkg = store_root.join("0000000000000000000000000000000b-newpkg");
        let new_bin = new_pkg.join("bin");
        fs::create_dir_all(&new_bin).expect("mkdir new bin");
        let new_file = new_bin.join("tool");
        fs::write(&new_file, payload).expect("write new file");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&new_pkg, &old_pkg).expect("symlink intermediate dir");
            assert!(!reader_svc.has(&digest).await.expect("intermediate symlink must fail closed"));
            assert!(reader_svc.open_read(&digest).await.expect("intermediate symlink open_read").is_none());
            fs::remove_file(&old_pkg).expect("remove intermediate symlink");
        }

        // Another process re-adopts the same digest at the live store path; the already-open
        // reader detects the updated index on disk and serves the refreshed file.
        writer_svc
            .register_batch(&[(digest.clone(), StoreBackedBlobRecord {
                relative_path: "0000000000000000000000000000000b-newpkg/bin/tool".to_string(),
                size: u64::try_from(payload.len()).expect("len"),
                immutable_stat_stamp: None,
            })])
            .expect("re-register live path");
        assert!(reader_svc.has(&digest).await.expect("refreshed has"));
        let mut reader = reader_svc.open_read(&digest).await.expect("refreshed open_read").expect("reader");
        let mut read_back = Vec::new();
        reader.read_to_end(&mut read_back).await.expect("read_to_end");
        assert_eq!(read_back, payload);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_16_readers_and_writers_lockfree_snapshot_scaling() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        fs::create_dir_all(&store_root).expect("mkdir store");

        let mut initial_items: Vec<(B3Digest, Vec<u8>)> = Vec::new();
        let mut initial_batch: Vec<(B3Digest, StoreBackedBlobRecord)> = Vec::new();
        for idx in 0..16_u32 {
            let rel = format!("00000000000000000000000000000{idx:03}-seed/file.bin");
            let full = store_root.join(&rel);
            fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
            let payload = format!("seed-payload-{idx}-immutable-content").into_bytes();
            fs::write(&full, &payload).expect("write seed");
            let digest = B3Digest::from(blake3::hash(&payload).as_bytes());
            initial_batch.push((digest.clone(), StoreBackedBlobRecord {
                relative_path: rel,
                size: u64::try_from(payload.len()).expect("len"),
                immutable_stat_stamp: None,
            }));
            initial_items.push((digest, payload));
        }

        let svc = Arc::new(StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir,
            store_root.clone(),
            false,
        ));
        let added = svc.register_batch(&initial_batch).expect("register initial");
        assert_eq!(added, 16);
        assert_eq!(svc.snapshot_generation(), 1);

        let initial_items = Arc::new(initial_items);
        let mut tasks = Vec::new();

        // 16 concurrent reader tasks hammering has() + open_read() against RCU snapshots.
        for reader_id in 0..16_usize {
            let svc = Arc::clone(&svc);
            let items = Arc::clone(&initial_items);
            tasks.push(tokio::spawn(async move {
                for round in 0..32_usize {
                    let (digest, expected) = &items[(reader_id + round) % items.len()];
                    assert!(svc.has(digest).await.expect("concurrent has"));
                    let mut reader = svc.open_read(digest).await.expect("concurrent open_read").expect("present");
                    let mut buf = Vec::new();
                    reader.read_to_end(&mut buf).await.expect("read_to_end");
                    assert_eq!(&buf, expected);
                }
            }));
        }

        // Concurrent writers registering new batches while 16 readers never stall behind fsyncs.
        let mut dynamic_items: Vec<(B3Digest, Vec<u8>)> = Vec::new();
        let mut writer_tasks = Vec::new();
        for writer_id in 0..4_u32 {
            let mut batch = Vec::new();
            let mut owned = Vec::new();
            for item_idx in 0..4_u32 {
                let rel = format!("0000000000000000000000000001{writer_id:02}{item_idx:02}-dyn/blob.dat");
                let full = store_root.join(&rel);
                fs::create_dir_all(full.parent().expect("parent")).expect("mkdir dyn");
                let payload = format!("dynamic-writer-{writer_id}-item-{item_idx}").into_bytes();
                fs::write(&full, &payload).expect("write dyn");
                let digest = B3Digest::from(blake3::hash(&payload).as_bytes());
                batch.push((digest.clone(), StoreBackedBlobRecord {
                    relative_path: rel,
                    size: u64::try_from(payload.len()).expect("len"),
                    immutable_stat_stamp: None,
                }));
                owned.push((digest, payload));
            }
            dynamic_items.extend(owned);
            let svc = Arc::clone(&svc);
            writer_tasks.push(tokio::task::spawn_blocking(move || svc.register_batch(&batch).expect("writer batch")));
        }

        for handle in tasks {
            handle.await.expect("reader task join");
        }
        let mut dynamic_added = 0_usize;
        for handle in writer_tasks {
            dynamic_added += handle.await.expect("writer task join");
        }
        assert_eq!(dynamic_added, 16);
        assert!(svc.snapshot_generation() >= 5);

        for (digest, expected) in &dynamic_items {
            assert!(svc.has(digest).await.expect("post-write has"));
            let mut reader = svc.open_read(digest).await.expect("post-write open_read").expect("present");
            let mut buf = Vec::new();
            reader.read_to_end(&mut buf).await.expect("read_to_end");
            assert_eq!(&buf, expected);
        }
    }

    #[test]
    fn posix_backslash_filename_validation_accepts_systemd_units_and_rejects_traversals() {
        for bad in [
            "",
            "/",
            "/abs",
            "../escape",
            "a/../b",
            "..\\escape",
            "a\\..",
            "a\\..\\b",
            "\0",
            "a\0b",
        ] {
            assert!(
                validate_store_backed_relative_path(bad).is_err(),
                "expected traversal or invalid relative path to be rejected: {bad:?}"
            );
        }

        let systemd_unit = "etc/systemd/system/system-systemd\\x2dmute\\x2dconsole.slice";
        #[cfg(unix)]
        assert!(
            validate_store_backed_relative_path(systemd_unit).is_ok(),
            "POSIX systemd escaped unit filename must be accepted on Unix"
        );
        #[cfg(not(unix))]
        assert!(
            validate_store_backed_relative_path(systemd_unit).is_err(),
            "backslashes must be rejected on non-Unix platforms"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn immutable_stat_stamp_fast_path_accepts_readonly_and_invalidates_on_chmod_tamper() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        let pkg_dir = store_root.join("00000000000000000000000000000099-immut");
        fs::create_dir_all(&pkg_dir).expect("mkdir pkg");

        let writable_file = pkg_dir.join("writable.txt");
        let writable_payload = b"writable-payload";
        fs::write(&writable_file, writable_payload).expect("write writable");
        fs::set_permissions(&writable_file, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let writable_digest = B3Digest::from(blake3::hash(writable_payload).as_bytes());

        let readonly_file = pkg_dir.join("readonly.txt");
        let readonly_payload = b"exact-16-byte-ok";
        fs::write(&readonly_file, readonly_payload).expect("write readonly");
        fs::set_permissions(&readonly_file, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
        let readonly_fd = fs::File::open(&readonly_file).expect("open readonly");
        let pre_fstat = readonly_fd.metadata().expect("pre fstat");
        let post_fstat = readonly_fd.metadata().expect("post fstat");
        let original_mtime = filetime::FileTime::from_last_modification_time(&pre_fstat);
        let readonly_digest = B3Digest::from(blake3::hash(readonly_payload).as_bytes());

        // Racy-git age guard: fresh ctime (< 1s old) is rejected; aged ctime (>= 1s old) is admitted.
        assert_eq!(
            ImmutableStatStamp::from_verified_fd_pair(&pre_fstat, &post_fstat, SystemTime::now()),
            None,
            "freshly created file within 1s racy-git window must not receive an ImmutableStatStamp"
        );
        let aged_now = SystemTime::now() + Duration::from_secs(2);
        let verified_stamp = ImmutableStatStamp::from_verified_fd_pair(&pre_fstat, &post_fstat, aged_now)
            .expect("aged readonly fd pair must produce verified stamp");

        // Unverified record with `immutable_stat_stamp: None` must NOT be path-stamped by register_batch!
        let unstamped_ro_file = pkg_dir.join("unstamped-ro.txt");
        let unstamped_ro_payload = b"unstamped-ro-16b";
        fs::write(&unstamped_ro_file, unstamped_ro_payload).expect("write unstamped ro");
        fs::set_permissions(&unstamped_ro_file, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
        let unstamped_ro_digest = B3Digest::from(blake3::hash(unstamped_ro_payload).as_bytes());

        let svc = StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir.clone(),
            store_root.clone(),
            false,
        );
        svc.register_batch(&[
            (writable_digest, StoreBackedBlobRecord {
                relative_path: "00000000000000000000000000000099-immut/writable.txt".to_string(),
                size: u64::try_from(writable_payload.len()).expect("len"),
                immutable_stat_stamp: None,
            }),
            (unstamped_ro_digest, StoreBackedBlobRecord {
                relative_path: "00000000000000000000000000000099-immut/unstamped-ro.txt".to_string(),
                size: u64::try_from(unstamped_ro_payload.len()).expect("len"),
                immutable_stat_stamp: None,
            }),
            (readonly_digest, StoreBackedBlobRecord {
                relative_path: "00000000000000000000000000000099-immut/readonly.txt".to_string(),
                size: u64::try_from(readonly_payload.len()).expect("len"),
                immutable_stat_stamp: Some(verified_stamp),
            }),
        ])
        .expect("register batch");

        // Missing digest returns NotInLayer.
        let missing_digest = B3Digest::from(blake3::hash(b"not-in-this-layer").as_bytes());
        assert_eq!(
            svc.verify_immutable_blob_stat_fast(&missing_digest, 17).await.expect("fast check missing"),
            FastStatCheck::NotInLayer
        );

        // Writable 0644 file never gets a fast-path stamp -> MustFullVerify.
        assert_eq!(
            svc.verify_immutable_blob_stat_fast(&writable_digest, u64::try_from(writable_payload.len()).unwrap())
                .await
                .expect("fast check writable"),
            FastStatCheck::MustFullVerify
        );

        // Read-only file registered WITHOUT an fd-verified stamp must NOT be path-stamped ->
        // MustFullVerify.
        assert_eq!(
            svc.verify_immutable_blob_stat_fast(
                &unstamped_ro_digest,
                u64::try_from(unstamped_ro_payload.len()).expect("len")
            )
            .await
            .expect("fast check unstamped ro"),
            FastStatCheck::MustFullVerify
        );

        // Read-only 0444 file registered WITH fd-verified stamp -> FastStatCheck::Hit.
        let readonly_len = u64::try_from(readonly_payload.len()).expect("len");
        assert_eq!(
            svc.verify_immutable_blob_stat_fast(&readonly_digest, readonly_len)
                .await
                .expect("fast check readonly"),
            FastStatCheck::Hit
        );
        drop(svc);

        // Persisted v2 stamp survives reopen.
        let reopened = StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir.clone(),
            store_root.clone(),
            true,
        );
        assert_eq!(
            reopened
                .verify_immutable_blob_stat_fast(&readonly_digest, readonly_len)
                .await
                .expect("fast check reopened"),
            FastStatCheck::Hit
        );

        // Tamper attack: chmod +w, same-length overwrite, restore original mtime, chmod 0444.
        tokio::time::sleep(Duration::from_millis(20)).await;
        fs::set_permissions(&readonly_file, fs::Permissions::from_mode(0o644)).expect("chmod +w");
        fs::write(&readonly_file, b"EXACT-16-BYTE-XX").expect("overwrite same length");
        filetime::set_file_mtime(&readonly_file, original_mtime).expect("restore mtime");
        fs::set_permissions(&readonly_file, fs::Permissions::from_mode(0o444)).expect("chmod 0444");

        // Kernel ctime changed -> fast-path MUST return MustFullVerify AND open_read MUST refuse tampered
        // bytes!
        assert_eq!(
            reopened
                .verify_immutable_blob_stat_fast(&readonly_digest, readonly_len)
                .await
                .expect("fast check after tamper"),
            FastStatCheck::MustFullVerify
        );
        assert!(
            reopened.open_read(&readonly_digest).await.expect("open_read after tamper").is_none(),
            "open_read defense-in-depth must refuse serving tampered bytes when ImmutableStatStamp mismatches"
        );

        fs::set_permissions(&readonly_file, fs::Permissions::from_mode(0o644)).expect("restore perms for cleanup");
        fs::set_permissions(&unstamped_ro_file, fs::Permissions::from_mode(0o644)).expect("restore perms for cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_v1_index_loads_cleanly_and_backfills_to_v2_on_flush() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        let pkg_dir = store_root.join("000000000000000000000000000000v1-legacy");
        fs::create_dir_all(&pkg_dir).expect("mkdir pkg");

        let payload = b"legacy-v1-readonly-blob";
        let file_path = pkg_dir.join("data.bin");
        fs::write(&file_path, payload).expect("write legacy");
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
        let digest = B3Digest::from(blake3::hash(payload).as_bytes());
        let rel = "000000000000000000000000000000v1-legacy/data.bin".to_string();
        let digest_bytes: [u8; 32] = digest.as_slice().try_into().expect("32 bytes");
        let size = u64::try_from(payload.len()).expect("len");

        // Write a genuine v1 index file on disk.
        let v1_entries = vec![DiskIndexEntryV1 {
            digest: digest_bytes,
            relative_path: rel.clone(),
            size,
        }];
        let v1_payload = postcard::to_allocvec(&v1_entries).expect("encode v1");
        let index_path = state_dir.join(STORE_BACKED_BLOBS_INDEX_FILENAME);
        let mut f = fs::File::create(&index_path).expect("create v1 index");
        f.write_all(INDEX_MAGIC).expect("magic");
        f.write_all(&INDEX_VERSION_V1.to_le_bytes()).expect("v1 version");
        f.write_all(&v1_payload).expect("v1 payload");
        f.sync_all().expect("sync");
        drop(f);

        let svc = StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir.clone(),
            store_root.clone(),
            false,
        );
        assert!(svc.has(&digest).await.expect("v1 has"));
        // Legacy v1 entry has no stamp yet -> fast-path returns MustFullVerify.
        assert_eq!(
            svc.verify_immutable_blob_stat_fast(&digest, size).await.expect("v1 fast check"),
            FastStatCheck::MustFullVerify
        );

        // Fd-verified backfill via single open fd (aged timestamp passes racy-git guard).
        let aged_now = SystemTime::now() + Duration::from_secs(2);
        let (is_valid, maybe_update) = svc
            .verify_store_backed_file_and_capture_stamp(&digest, size, aged_now)
            .await
            .expect("verify and capture")
            .expect("store-backed entry");
        assert!(is_valid);
        let update = maybe_update.expect("aged readonly backfill stamp");
        assert_eq!(update.1, rel);
        svc.record_verified_immutable_stamps(vec![update]).await;
        assert_eq!(
            svc.verify_immutable_blob_stat_fast(&digest, size).await.expect("in-mem backfilled"),
            FastStatCheck::Hit
        );
        svc.flush_backfill().await.expect("flush backfill");
        drop(svc);

        // Reopen fresh from disk: v2 index was flushed and hits fast-path immediately.
        let reopened = StoreBackedBlobService::new(Arc::new(MemoryBlobService::default()), state_dir, store_root, true);
        assert_eq!(
            reopened.verify_immutable_blob_stat_fast(&digest, size).await.expect("reopened v2 fast check"),
            FastStatCheck::Hit
        );

        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o644)).expect("restore perms");
    }

    #[tokio::test]
    async fn index_loader_rejects_trailing_garbage_and_duplicate_keys_fail_closed() {
        use std::io::Write as _;

        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        fs::create_dir_all(&store_root).expect("mkdir store");
        let index_path = state_dir.join(STORE_BACKED_BLOBS_INDEX_FILENAME);
        let digest = B3Digest::from(blake3::hash(b"dup-or-trailing").as_bytes());
        let digest_bytes: [u8; 32] = digest.as_slice().try_into().expect("32 bytes");

        // 1) Valid v2 payload followed by trailing garbage bytes -> must fail closed.
        let single_payload = postcard::to_allocvec(&vec![DiskIndexEntryV2 {
            digest: digest_bytes,
            relative_path: "000000000000000000000000000000t1-pkg/a".to_string(),
            size: 15,
            immutable_stat_stamp: None,
        }])
        .expect("encode single");
        {
            let mut f = fs::File::create(&index_path).expect("create trailing index");
            f.write_all(INDEX_MAGIC).expect("magic");
            f.write_all(&INDEX_VERSION_V2.to_le_bytes()).expect("version");
            f.write_all(&single_payload).expect("payload");
            f.write_all(b"TRAILING-GARBAGE").expect("trailing bytes");
            f.sync_all().expect("sync");
        }
        let err = load_index_from_disk(&index_path).expect_err("trailing garbage must fail closed");
        assert!(err.to_string().contains("trailing bytes"), "unexpected error: {err}");

        // 2) Duplicate digest keys -> must fail closed.
        let dup_payload = postcard::to_allocvec(&vec![
            DiskIndexEntryV2 {
                digest: digest_bytes,
                relative_path: "000000000000000000000000000000d1-pkg/a".to_string(),
                size: 15,
                immutable_stat_stamp: None,
            },
            DiskIndexEntryV2 {
                digest: digest_bytes,
                relative_path: "000000000000000000000000000000d2-pkg/b".to_string(),
                size: 15,
                immutable_stat_stamp: None,
            },
        ])
        .expect("encode dup");
        {
            let mut f = fs::File::create(&index_path).expect("create dup index");
            f.write_all(INDEX_MAGIC).expect("magic");
            f.write_all(&INDEX_VERSION_V2.to_le_bytes()).expect("version");
            f.write_all(&dup_payload).expect("payload");
            f.sync_all().expect("sync");
        }
        let err = load_index_from_disk(&index_path).expect_err("duplicate digest keys must fail closed");
        assert!(err.to_string().contains("duplicate digest"), "unexpected error: {err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reload_preserves_unflushed_backfill_stamps_and_flock_serializes_multi_writer_rmw() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        let pkg = store_root.join("000000000000000000000000000000m3-pkg");
        fs::create_dir_all(&pkg).expect("mkdir pkg");

        let file_a = pkg.join("a.bin");
        let payload_a = b"backfill-merge-a";
        fs::write(&file_a, payload_a).expect("write a");
        fs::set_permissions(&file_a, fs::Permissions::from_mode(0o444)).expect("chmod a");
        let digest_a = B3Digest::from(blake3::hash(payload_a).as_bytes());
        let size_a = u64::try_from(payload_a.len()).expect("len a");

        let file_b = pkg.join("b.bin");
        let payload_b = b"concurrent-writer-b";
        fs::write(&file_b, payload_b).expect("write b");
        let digest_b = B3Digest::from(blake3::hash(payload_b).as_bytes());
        let size_b = u64::try_from(payload_b.len()).expect("len b");

        let svc_a = StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir.clone(),
            store_root.clone(),
            false,
        );
        let svc_b = StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir.clone(),
            store_root.clone(),
            false,
        );

        // Register A unstamped, then backfill A's stamp in memory on svc_a (NOT yet flushed to disk).
        svc_a
            .register_batch(&[(digest_a, StoreBackedBlobRecord {
                relative_path: "000000000000000000000000000000m3-pkg/a.bin".to_string(),
                size: size_a,
                immutable_stat_stamp: None,
            })])
            .expect("register a");
        let aged_now = SystemTime::now() + Duration::from_secs(2);
        let (ok, stamp_a) = svc_a
            .verify_store_backed_file_and_capture_stamp(&digest_a, size_a, aged_now)
            .await
            .expect("verify a")
            .expect("entry a");
        assert!(ok);
        svc_a.record_verified_immutable_stamps(vec![stamp_a.expect("stamp a")]).await;
        assert_eq!(svc_a.verify_immutable_blob_stat_fast(&digest_a, size_a).await.expect("fast a"), FastStatCheck::Hit);

        // Separate service instance B registers B to disk (changing the on-disk index stamp).
        svc_b
            .register_batch(&[(digest_b, StoreBackedBlobRecord {
                relative_path: "000000000000000000000000000000m3-pkg/b.bin".to_string(),
                size: size_b,
                immutable_stat_stamp: None,
            })])
            .expect("register b");

        // Trigger ReloadIfChanged on svc_a by looking up B -> svc_a MUST see B AND keep A's unflushed
        // backfill stamp!
        assert!(svc_a.has(&digest_b).await.expect("svc_a sees b after reload"));
        assert_eq!(
            svc_a
                .verify_immutable_blob_stat_fast(&digest_a, size_a)
                .await
                .expect("fast a preserved across reload"),
            FastStatCheck::Hit,
            "ReloadIfChanged must preserve/merge unflushed in-memory backfill stamps"
        );

        // Flush svc_a and verify BOTH A's stamp and B's entry survive on disk.
        svc_a.flush_backfill().await.expect("flush svc_a");
        let reopened = StoreBackedBlobService::new(Arc::new(MemoryBlobService::default()), state_dir, store_root, true);
        assert!(reopened.has(&digest_b).await.expect("reopened sees b"));
        assert_eq!(
            reopened.verify_immutable_blob_stat_fast(&digest_a, size_a).await.expect("reopened fast a"),
            FastStatCheck::Hit
        );

        fs::set_permissions(&file_a, fs::Permissions::from_mode(0o644)).expect("restore perms");
    }
}
