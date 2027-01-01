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

const INDEX_MAGIC: &[u8; 12] = b"MANTLEZCB1\0\0";
const INDEX_VERSION_V1: u32 = 1;
const INDEX_VERSION_V2: u32 = 2;
const INDEX_HEADER_BYTES: usize = 16;
const MAX_STORE_BACKED_INDEX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_STORE_BACKED_INDEX_ENTRIES: usize = 4_000_000;
const MAX_RELATIVE_PATH_BYTES: usize = 4_096;
const INDEX_ACTOR_CHANNEL_CAPACITY: usize = 128;
const FORCE_FULL_BLOB_REHASH_ENV: &str = "MANTLE_FORCE_FULL_BLOB_REHASH";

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
    fn from_readonly_regular_metadata(meta: &fs::Metadata) -> Option<Self> {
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
}

/// One immutable on-disk file location backing a castore BLAKE3 blob digest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StoreBackedBlobRecord {
    /// Clean slash-separated relative path under `<store-prefix>`
    /// (e.g. `<32-nixbase32>-<name>` or `<32-nixbase32>-<name>/bin/tool`).
    pub relative_path: String,
    /// Exact observed file length in bytes.
    pub size: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct IndexedBlobEntry {
    record: StoreBackedBlobRecord,
    immutable_stat_stamp: Option<ImmutableStatStamp>,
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
    entries: HashMap<[u8; 32], IndexedBlobEntry>,
    disk_stamp: Option<IndexDiskStamp>,
    checked_disk: bool,
}

pub(crate) type VerifiedStampUpdate = ([u8; 32], String, u64, ImmutableStatStamp);
type LoadedIndexEntries = (HashMap<[u8; 32], IndexedBlobEntry>, Option<IndexDiskStamp>);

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
        reply: std_mpsc::SyncSender<()>,
    },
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
                let result = apply_register_batch(&state_dir, &store_root, &index_path, &current, &batch);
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
                    Ok((entries, disk_stamp)) => {
                        let published = Arc::new(StoreBackedBlobIndex {
                            entries,
                            disk_stamp,
                            checked_disk: true,
                        });
                        snapshot_tx.send_replace(Arc::clone(&published));
                        snapshot_generation.fetch_add(1, AtomicOrdering::Release);
                        current = Arc::clone(&published);
                        dirty_backfill = false;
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
                let _ = reply.try_send(());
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
            && entry.record.relative_path == *relative_path
            && entry.record.size == *size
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

fn flush_backfilled_stamps(state_dir: &Path, index_path: &Path, current: &StoreBackedBlobIndex) -> Result<(), Error> {
    let (mut disk_entries, _) = load_index_from_disk(index_path)?;
    let mut merged_any = false;
    for (key, in_mem) in &current.entries {
        if let Some(stamp) = in_mem.immutable_stat_stamp
            && let Some(disk_entry) = disk_entries.get_mut(key)
            && disk_entry.immutable_stat_stamp.is_none()
            && disk_entry.record == in_mem.record
        {
            disk_entry.immutable_stat_stamp = Some(stamp);
            merged_any = true;
        }
    }
    if merged_any {
        let _ = persist_index_atomically(state_dir, index_path, &disk_entries)?;
    }
    Ok(())
}

fn apply_register_batch(
    state_dir: &Path,
    store_root: &Path,
    index_path: &Path,
    current: &StoreBackedBlobIndex,
    batch: &[(B3Digest, StoreBackedBlobRecord)],
) -> Result<(usize, StoreBackedBlobIndex), Error> {
    // Ensure any existing on-disk index entries are merged before rewriting.
    let mut staged = if !current.checked_disk {
        let (disk_entries, _) = load_index_from_disk(index_path)?;
        disk_entries
    } else {
        current.entries.clone()
    };

    let canonical_store_root = fs::canonicalize(store_root).ok();
    let mut newly_added: usize = 0;
    for (digest, record) in batch {
        let key: [u8; 32] = digest
            .as_slice()
            .try_into()
            .map_err(|_| Error::BlobService("store-backed blob digest did not have 32 bytes".to_string()))?;
        if let Some(existing) = staged.get_mut(&key) {
            if existing.record.size != record.size {
                return Err(Error::BlobService(format!(
                    "store-backed blob size conflict for {}: existing={} bytes ({}), new={} bytes ({})",
                    digest, existing.record.size, existing.record.relative_path, record.size, record.relative_path
                )));
            }
            let existing_live = canonical_store_root
                .as_deref()
                .and_then(|root| resolve_verified_file_with_root(root, &existing.record).ok().flatten());
            if let Some((_, meta)) = existing_live {
                if existing.immutable_stat_stamp.is_none() && existing.record.relative_path == record.relative_path {
                    existing.immutable_stat_stamp = ImmutableStatStamp::from_readonly_regular_metadata(&meta);
                }
            } else {
                let immutable_stat_stamp =
                    capture_immutable_stat_stamp_with_root(canonical_store_root.as_deref(), record);
                *existing = IndexedBlobEntry {
                    record: record.clone(),
                    immutable_stat_stamp,
                };
            }
        } else {
            if staged.len() >= MAX_STORE_BACKED_INDEX_ENTRIES {
                return Err(Error::BlobService(format!(
                    "store-backed blob index exceeds limit {MAX_STORE_BACKED_INDEX_ENTRIES}"
                )));
            }
            let immutable_stat_stamp = capture_immutable_stat_stamp_with_root(canonical_store_root.as_deref(), record);
            staged.insert(key, IndexedBlobEntry {
                record: record.clone(),
                immutable_stat_stamp,
            });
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

fn capture_immutable_stat_stamp_with_root(
    canonical_store_root: Option<&Path>,
    record: &StoreBackedBlobRecord,
) -> Option<ImmutableStatStamp> {
    let root = canonical_store_root?;
    let (_, meta) = resolve_verified_file_with_root(root, record).ok()??;
    ImmutableStatStamp::from_readonly_regular_metadata(&meta)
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
        self.actor_tx.take();
        if let Some(handle) = self.actor_thread.take() {
            let _ = handle.join();
        }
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

    fn reload_entry_if_disk_changed(&self, key: &[u8; 32]) -> io::Result<Option<IndexedBlobEntry>> {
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

    fn lookup_entry(&self, digest: &B3Digest) -> io::Result<Option<IndexedBlobEntry>> {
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

    fn resolve_digest_file(&self, digest: &B3Digest) -> io::Result<Option<(PathBuf, u64)>> {
        let Some(entry) = self.lookup_entry(digest)? else {
            return Ok(None);
        };
        if let Some((path, _)) = self.resolve_verified_file_with_metadata(&entry.record)? {
            return Ok(Some((path, entry.record.size)));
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
        let Some((path, _)) = self.resolve_verified_file_with_metadata(&refreshed.record)? else {
            return Ok(None);
        };
        Ok(Some((path, refreshed.record.size)))
    }

    /// Fast tamper-evident completeness check for strictly read-only store-backed blobs.
    ///
    /// Returns `Ok(Some(true))` **ONLY** when:
    /// - `MANTLE_FORCE_FULL_BLOB_REHASH` is NOT set (`"1"` or `"true"`),
    /// - an indexed store-backed record exists with a recorded `ImmutableStatStamp` and matching
    ///   `declared_size`,
    /// - the backing path resolves with no symlinks under canonical `store_root` to a regular file
    ///   of length `declared_size`,
    /// - on Unix, the file has NO write bits (`mode & 0o222 == 0`) AND `(dev, ino, mtime_secs,
    ///   mtime_nanos, ctime_secs, ctime_nanos)` matches the recorded stamp identically.
    ///
    /// Returns `Ok(None)` in ALL other cases so callers fall back to full
    /// streaming BLAKE3 verification (and fail closed on any tampering).
    pub fn verify_immutable_blob_stat_fast(&self, digest: &B3Digest, declared_size: u64) -> io::Result<Option<bool>> {
        if force_full_blob_rehash_enabled() {
            return Ok(None);
        }
        let Some(entry) = self.lookup_entry(digest)? else {
            return Ok(None);
        };
        if self.entry_matches_immutable_stamp(&entry, declared_size)? {
            return Ok(Some(true));
        }
        let key: [u8; 32] = digest
            .as_slice()
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid BLAKE3 digest length"))?;
        let Some(refreshed) = self.reload_entry_if_disk_changed(&key)? else {
            return Ok(None);
        };
        if refreshed != entry && self.entry_matches_immutable_stamp(&refreshed, declared_size)? {
            return Ok(Some(true));
        }
        Ok(None)
    }

    fn entry_matches_immutable_stamp(&self, entry: &IndexedBlobEntry, declared_size: u64) -> io::Result<bool> {
        let Some(recorded_stamp) = entry.immutable_stat_stamp else {
            return Ok(false);
        };
        if entry.record.size != declared_size {
            return Ok(false);
        }
        let Some((_path, meta)) = self.resolve_verified_file_with_metadata(&entry.record)? else {
            return Ok(false);
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() != declared_size {
            return Ok(false);
        }
        Ok(ImmutableStatStamp::from_readonly_regular_metadata(&meta) == Some(recorded_stamp))
    }

    /// Capture a candidate read-only stat stamp for an unstamped store-backed entry
    /// so a caller can backfill it after a full streaming BLAKE3 check succeeds.
    pub(crate) async fn snapshot_readonly_stat_stamp_for_backfill(
        &self,
        digest: &B3Digest,
        declared_size: u64,
    ) -> io::Result<Option<(String, ImmutableStatStamp)>> {
        if self.read_only || force_full_blob_rehash_enabled() {
            return Ok(None);
        }
        let Some(entry) = self.lookup_entry(digest)? else {
            return Ok(None);
        };
        if entry.immutable_stat_stamp.is_some() || entry.record.size != declared_size {
            return Ok(None);
        }
        if self.inner.has(digest).await? {
            return Ok(None);
        }
        let Some((_path, meta)) = self.resolve_verified_file_with_metadata(&entry.record)? else {
            return Ok(None);
        };
        let Some(stamp) = ImmutableStatStamp::from_readonly_regular_metadata(&meta) else {
            return Ok(None);
        };
        Ok(Some((entry.record.relative_path, stamp)))
    }

    /// Record immutable stat stamps newly verified by full streaming BLAKE3 checks.
    pub(crate) fn record_verified_immutable_stamps(&self, stamps: Vec<VerifiedStampUpdate>) {
        if self.read_only || stamps.is_empty() {
            return;
        }
        let Some(tx) = &self.actor_tx else {
            return;
        };
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        if tx
            .send(IndexActorCommand::BackfillStamps {
                stamps,
                reply: reply_tx,
            })
            .is_ok()
        {
            let _ = reply_rx.recv();
        }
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
        Ok(self.resolve_digest_file(digest)?.is_some())
    }

    async fn open_read(&self, digest: &B3Digest) -> io::Result<Option<Box<dyn BlobReader>>> {
        if let Some(reader) = self.inner.open_read(digest).await? {
            return Ok(Some(reader));
        }
        let Some((path, expected_size)) = self.resolve_digest_file(digest)? else {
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
        if !meta.is_file() || meta.len() != expected_size {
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
        if self.resolve_digest_file(digest)?.is_some() {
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
    let meta = match fs::symlink_metadata(index_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((HashMap::new(), None)),
        Err(err) => {
            return Err(Error::BlobService(format!(
                "inspecting store-backed blob index '{}': {err}",
                index_path.display()
            )));
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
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
    let bytes = fs::read(index_path).map_err(|err| {
        Error::BlobService(format!("reading store-backed blob index '{}': {err}", index_path.display()))
    })?;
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
) -> Result<HashMap<[u8; 32], IndexedBlobEntry>, Error> {
    let entries: Vec<DiskIndexEntryV2> = match version {
        INDEX_VERSION_V1 => {
            let v1_entries: Vec<DiskIndexEntryV1> = postcard::from_bytes(payload).map_err(|err| {
                Error::BlobService(format!("decoding v1 store-backed blob index '{}': {err}", index_path.display()))
            })?;
            v1_entries
                .into_iter()
                .map(|entry| DiskIndexEntryV2 {
                    digest: entry.digest,
                    relative_path: entry.relative_path,
                    size: entry.size,
                    immutable_stat_stamp: None,
                })
                .collect()
        }
        INDEX_VERSION_V2 => postcard::from_bytes(payload).map_err(|err| {
            Error::BlobService(format!("decoding store-backed blob index '{}': {err}", index_path.display()))
        })?,
        _ => {
            return Err(Error::BlobService(format!(
                "unsupported store-backed blob index '{}' version {version} (expected {INDEX_VERSION_V1} or {INDEX_VERSION_V2})",
                index_path.display()
            )));
        }
    };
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
        map.insert(entry.digest, IndexedBlobEntry {
            record: StoreBackedBlobRecord {
                relative_path: entry.relative_path,
                size: entry.size,
            },
            immutable_stat_stamp: entry.immutable_stat_stamp,
        });
    }
    Ok(map)
}

fn persist_index_atomically(
    state_dir: &Path,
    index_path: &Path,
    entries: &HashMap<[u8; 32], IndexedBlobEntry>,
) -> Result<Option<IndexDiskStamp>, Error> {
    assert!(entries.len() <= MAX_STORE_BACKED_INDEX_ENTRIES);
    let mut sorted: Vec<DiskIndexEntryV2> = entries
        .iter()
        .map(|(digest, entry)| DiskIndexEntryV2 {
            digest: *digest,
            relative_path: entry.record.relative_path.clone(),
            size: entry.record.size,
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
        let original_mtime = filetime::FileTime::from_last_modification_time(
            &fs::symlink_metadata(&readonly_file).expect("stat readonly"),
        );
        let readonly_digest = B3Digest::from(blake3::hash(readonly_payload).as_bytes());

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
            }),
            (readonly_digest, StoreBackedBlobRecord {
                relative_path: "00000000000000000000000000000099-immut/readonly.txt".to_string(),
                size: u64::try_from(readonly_payload.len()).expect("len"),
            }),
        ])
        .expect("register batch");

        // Writable 0644 file never gets a fast-path stamp -> falls back to full BLAKE3.
        assert_eq!(
            svc.verify_immutable_blob_stat_fast(&writable_digest, u64::try_from(writable_payload.len()).unwrap())
                .expect("fast check writable"),
            None
        );

        // Read-only 0444 file gets a valid immutable stat stamp -> fast-path Ok(Some(true)).
        let readonly_len = u64::try_from(readonly_payload.len()).expect("len");
        assert_eq!(
            svc.verify_immutable_blob_stat_fast(&readonly_digest, readonly_len).expect("fast check readonly"),
            Some(true)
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
                .expect("fast check reopened"),
            Some(true)
        );

        // Tamper attack: chmod +w, same-length overwrite, restore original mtime, chmod 0444.
        tokio::time::sleep(Duration::from_millis(20)).await;
        fs::set_permissions(&readonly_file, fs::Permissions::from_mode(0o644)).expect("chmod +w");
        fs::write(&readonly_file, b"EXACT-16-BYTE-XX").expect("overwrite same length");
        filetime::set_file_mtime(&readonly_file, original_mtime).expect("restore mtime");
        fs::set_permissions(&readonly_file, fs::Permissions::from_mode(0o444)).expect("chmod 0444");

        // Kernel ctime changed -> fast-path MUST return Ok(None) so full BLAKE3 runs and fails closed.
        assert_eq!(
            reopened
                .verify_immutable_blob_stat_fast(&readonly_digest, readonly_len)
                .expect("fast check after tamper"),
            None
        );

        fs::set_permissions(&readonly_file, fs::Permissions::from_mode(0o644)).expect("restore perms for cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_v1_index_loads_cleanly_and_backfills_to_v2_on_drop() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;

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
        // Legacy v1 entry has no stamp yet -> fast-path returns Ok(None).
        assert_eq!(svc.verify_immutable_blob_stat_fast(&digest, size).expect("v1 fast check"), None);

        // Simulate post-BLAKE3 backfill.
        let (backfill_rel, stamp) = svc
            .snapshot_readonly_stat_stamp_for_backfill(&digest, size)
            .await
            .expect("backfill snapshot")
            .expect("readonly backfill candidate");
        assert_eq!(backfill_rel, rel);
        svc.record_verified_immutable_stamps(vec![(digest_bytes, backfill_rel, size, stamp)]);
        assert_eq!(svc.verify_immutable_blob_stat_fast(&digest, size).expect("in-mem backfilled"), Some(true));
        drop(svc);

        // Reopen fresh from disk: v2 index was flushed on drop and hits fast-path immediately.
        let reopened = StoreBackedBlobService::new(Arc::new(MemoryBlobService::default()), state_dir, store_root, true);
        assert_eq!(
            reopened.verify_immutable_blob_stat_fast(&digest, size).expect("reopened v2 fast check"),
            Some(true)
        );

        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o644)).expect("restore perms");
    }
}
