#![forbid(unsafe_code)]
//! Non-blocking async PUT queue with read-your-writes coherence and a tiered
//! write-once pack store with deterministic byte-budget demotion and eviction.
//!
//! - [`TieredPackStore`] persists content-addressed, write-once cache entries (`o/...` immutable
//!   blobs and `m/...` mutable manifests) with BLAKE3-256 envelope + payload integrity checks and
//!   deterministic hot-to-cold demotion and eviction driven by monotonic `write_seq` stamps.
//! - [`AsyncPutQueue`] accepts cache writes non-blockingly into a bounded in-memory queue and
//!   coherent pending table so build callers never stall on disk fsync or remote cache uploads,
//!   while `get()` serves in-flight writes immediately with verified BLAKE3 digests.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::thread::JoinHandle;

use tempfile::Builder;
use thiserror::Error;
use tokio::sync::watch;

/// Maximum allowed UTF-8 key length in bytes.
pub const MAX_KEY_BYTES: usize = 4096;

/// Maximum number of background worker threads permitted per queue.
pub const MAX_WORKER_THREADS: usize = 64;

const PACK_MAGIC: [u8; 8] = *b"MNTLPK01";
const PACK_PREFIX_BYTES: usize = 64;
const PACK_HEADER_BYTES: usize = 96;
const PACK_FILE_EXTENSION: &str = "pack";
const PACK_ACTOR_CHANNEL_CAPACITY: usize = 256;
const QUEUE_ACTOR_CHANNEL_CAPACITY: usize = 512;

/// Mutability class of a cache key.
///
/// Content blobs (`o/...`) use [`Mutability::Immutable`] so an existing key
/// with a different digest is never overwritten. Manifest pointers (`m/...`)
/// opt into [`Mutability::Manifest`] to allow ordered replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mutability {
    Immutable,
    Manifest,
}

impl Mutability {
    fn encode(self) -> u8 {
        match self {
            Self::Immutable => 0,
            Self::Manifest => 1,
        }
    }

    fn decode(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Immutable),
            1 => Some(Self::Manifest),
            _ => None,
        }
    }
}

/// Storage tier currently holding an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackTier {
    Hot,
    Cold,
}

/// In-memory metadata for an indexed entry in [`TieredPackStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryMetadata {
    pub tier: PackTier,
    pub entry_digest: [u8; 32],
    pub write_seq: u64,
    pub size_bytes: u64,
    pub mutability: Mutability,
}

/// Configuration for [`TieredPackStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TieredPackConfig {
    pub hot_dir: PathBuf,
    pub hot_budget_bytes: u64,
    pub cold_dir: Option<PathBuf>,
    pub cold_budget_bytes: u64,
    pub max_entry_bytes: u64,
}

/// Outcome of a synchronous write to [`TieredPackStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutOutcome {
    Inserted {
        entry_digest: [u8; 32],
        write_seq: u64,
    },
    UpdatedManifest {
        entry_digest: [u8; 32],
        write_seq: u64,
    },
    IdempotentNoOp {
        entry_digest: [u8; 32],
        write_seq: u64,
    },
    AlreadyPresentImmutable {
        existing_digest: [u8; 32],
        attempted_digest: [u8; 32],
    },
    /// Entry exceeds both hot and cold tier budgets and was skipped without
    /// writing or evicting existing cached entries.
    SkippedExceedsBudget,
}

/// Point-in-time counters for [`TieredPackStore`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TieredPackStats {
    pub hot_entries: usize,
    pub hot_bytes: u64,
    pub cold_entries: usize,
    pub cold_bytes: u64,
    pub demotions: u64,
    pub evictions: u64,
    pub integrity_failures: u64,
}

/// Errors produced by [`TieredPackStore`].
#[derive(Debug, Error)]
pub enum TieredPackError {
    #[error("invalid pack store config: {0}")]
    InvalidConfig(String),
    #[error("invalid cache key: {0}")]
    InvalidKey(String),
    #[error("entry size {actual_bytes} exceeds max_entry_bytes {max_bytes}")]
    EntryTooLarge { actual_bytes: u64, max_bytes: u64 },
    #[error("pack store I/O error ({context}): {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone)]
struct IndexEntry {
    file_name: String,
    entry_digest: [u8; 32],
    write_seq: u64,
    size_bytes: u64,
    mutability: Mutability,
}

#[derive(Debug, Default)]
struct PackState {
    hot: HashMap<String, IndexEntry>,
    cold: HashMap<String, IndexEntry>,
    hot_order: BTreeMap<u64, String>,
    cold_order: BTreeMap<u64, String>,
    hot_bytes: u64,
    cold_bytes: u64,
    next_write_seq: u64,
    demotions: u64,
    evictions: u64,
    integrity_failures: u64,
}

#[derive(Debug, Clone)]
struct PackSnapshotEntry {
    tier: PackTier,
    file_name: Arc<str>,
    entry_digest: [u8; 32],
    write_seq: u64,
    size_bytes: u64,
    mutability: Mutability,
}

type PackReadIndex = HashMap<Arc<str>, PackSnapshotEntry>;

#[derive(Debug, Default)]
struct PackAtomicStats {
    hot_entries: AtomicUsize,
    hot_bytes: AtomicU64,
    cold_entries: AtomicUsize,
    cold_bytes: AtomicU64,
    demotions: AtomicU64,
    evictions: AtomicU64,
    integrity_failures: AtomicU64,
}

impl PackAtomicStats {
    fn sync_from(&self, state: &PackState) {
        self.hot_entries.store(state.hot.len(), AtomicOrdering::Release);
        self.hot_bytes.store(state.hot_bytes, AtomicOrdering::Release);
        self.cold_entries.store(state.cold.len(), AtomicOrdering::Release);
        self.cold_bytes.store(state.cold_bytes, AtomicOrdering::Release);
        self.demotions.store(state.demotions, AtomicOrdering::Release);
        self.evictions.store(state.evictions, AtomicOrdering::Release);
        self.integrity_failures.store(state.integrity_failures, AtomicOrdering::Release);
    }

    fn snapshot(&self) -> TieredPackStats {
        TieredPackStats {
            hot_entries: self.hot_entries.load(AtomicOrdering::Acquire),
            hot_bytes: self.hot_bytes.load(AtomicOrdering::Acquire),
            cold_entries: self.cold_entries.load(AtomicOrdering::Acquire),
            cold_bytes: self.cold_bytes.load(AtomicOrdering::Acquire),
            demotions: self.demotions.load(AtomicOrdering::Acquire),
            evictions: self.evictions.load(AtomicOrdering::Acquire),
            integrity_failures: self.integrity_failures.load(AtomicOrdering::Acquire),
        }
    }
}

enum PreparePutReply {
    Immediate(PutOutcome),
    Proceed { write_seq: u64, target_tier: PackTier },
}

enum CommitPutReply {
    Done(PutOutcome),
    Retry,
}

enum QuarantineReply {
    Quarantined,
    Retry,
    Missing,
}

enum PackActorCommand {
    PreparePut {
        key: String,
        entry_digest: [u8; 32],
        mutability: Mutability,
        target_tier: Option<PackTier>,
        reply: std_mpsc::SyncSender<PreparePutReply>,
    },
    CommitPut {
        key: String,
        file_name: String,
        entry_digest: [u8; 32],
        write_seq: u64,
        value_len: u64,
        mutability: Mutability,
        target_tier: PackTier,
        dest_path: PathBuf,
        temp: tempfile::NamedTempFile,
        reply: std_mpsc::SyncSender<Result<CommitPutReply, TieredPackError>>,
    },
    QuarantineIfUnchanged {
        key: String,
        tier: PackTier,
        expected_write_seq: u64,
        expected_digest: [u8; 32],
        path: PathBuf,
        reply: std_mpsc::SyncSender<QuarantineReply>,
    },
}

fn build_pack_read_index(state: &PackState) -> PackReadIndex {
    let mut index = HashMap::with_capacity(state.hot.len().saturating_add(state.cold.len()));
    for (key, entry) in &state.hot {
        index.insert(Arc::from(key.as_str()), PackSnapshotEntry {
            tier: PackTier::Hot,
            file_name: Arc::from(entry.file_name.as_str()),
            entry_digest: entry.entry_digest,
            write_seq: entry.write_seq,
            size_bytes: entry.size_bytes,
            mutability: entry.mutability,
        });
    }
    for (key, entry) in &state.cold {
        index.insert(Arc::from(key.as_str()), PackSnapshotEntry {
            tier: PackTier::Cold,
            file_name: Arc::from(entry.file_name.as_str()),
            entry_digest: entry.entry_digest,
            write_seq: entry.write_seq,
            size_bytes: entry.size_bytes,
            mutability: entry.mutability,
        });
    }
    index
}

fn run_pack_store_actor(
    config: TieredPackConfig,
    mut state: PackState,
    snapshot_tx: watch::Sender<Arc<PackReadIndex>>,
    stats: Arc<PackAtomicStats>,
    cmd_rx: std_mpsc::Receiver<PackActorCommand>,
) {
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            PackActorCommand::PreparePut {
                key,
                entry_digest,
                mutability,
                target_tier,
                reply,
            } => {
                if let Some((_, existing)) = lookup_indexed(&state, &key) {
                    if existing.entry_digest == entry_digest {
                        let _ = reply.try_send(PreparePutReply::Immediate(PutOutcome::IdempotentNoOp {
                            entry_digest,
                            write_seq: existing.write_seq,
                        }));
                        continue;
                    }
                    if existing.mutability == Mutability::Immutable || mutability == Mutability::Immutable {
                        let _ = reply.try_send(PreparePutReply::Immediate(PutOutcome::AlreadyPresentImmutable {
                            existing_digest: existing.entry_digest,
                            attempted_digest: entry_digest,
                        }));
                        continue;
                    }
                }
                let Some(tier) = target_tier else {
                    let _ = reply.try_send(PreparePutReply::Immediate(PutOutcome::SkippedExceedsBudget));
                    continue;
                };
                let write_seq = allocate_write_seq(&mut state);
                let _ = reply.try_send(PreparePutReply::Proceed {
                    write_seq,
                    target_tier: tier,
                });
            }
            PackActorCommand::CommitPut {
                key,
                file_name,
                entry_digest,
                write_seq,
                value_len,
                mutability,
                target_tier,
                dest_path,
                temp,
                reply,
            } => {
                let result = commit_pack_put(
                    &config,
                    &mut state,
                    &snapshot_tx,
                    &stats,
                    key,
                    file_name,
                    entry_digest,
                    write_seq,
                    value_len,
                    mutability,
                    target_tier,
                    &dest_path,
                    temp,
                );
                let _ = reply.try_send(result);
            }
            PackActorCommand::QuarantineIfUnchanged {
                key,
                tier,
                expected_write_seq,
                expected_digest,
                path,
                reply,
            } => {
                let outcome = match lookup_indexed(&state, &key) {
                    Some((cur_tier, cur_entry))
                        if cur_tier == tier
                            && cur_entry.write_seq == expected_write_seq
                            && cur_entry.entry_digest == expected_digest =>
                    {
                        quarantine_indexed_entry(&mut state, tier, &key, &path);
                        stats.sync_from(&state);
                        snapshot_tx.send_replace(Arc::new(build_pack_read_index(&state)));
                        QuarantineReply::Quarantined
                    }
                    Some(_) => QuarantineReply::Retry,
                    None => QuarantineReply::Missing,
                };
                let _ = reply.try_send(outcome);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_pack_put(
    config: &TieredPackConfig,
    state: &mut PackState,
    snapshot_tx: &watch::Sender<Arc<PackReadIndex>>,
    stats: &PackAtomicStats,
    key: String,
    file_name: String,
    entry_digest: [u8; 32],
    write_seq: u64,
    value_len: u64,
    mutability: Mutability,
    target_tier: PackTier,
    dest_path: &Path,
    temp: tempfile::NamedTempFile,
) -> Result<CommitPutReply, TieredPackError> {
    let existing_tier = if let Some((tier, existing)) = lookup_indexed(state, &key) {
        if existing.entry_digest == entry_digest {
            return Ok(CommitPutReply::Done(PutOutcome::IdempotentNoOp {
                entry_digest,
                write_seq: existing.write_seq,
            }));
        }
        if existing.mutability == Mutability::Immutable || mutability == Mutability::Immutable {
            return Ok(CommitPutReply::Done(PutOutcome::AlreadyPresentImmutable {
                existing_digest: existing.entry_digest,
                attempted_digest: entry_digest,
            }));
        }
        if existing.write_seq > write_seq {
            // A newer manifest commit raced ahead while the caller wrote its temp file.
            drop(temp);
            return Ok(CommitPutReply::Retry);
        }
        Some(tier)
    } else {
        None
    };

    temp.persist(dest_path).map_err(|err| TieredPackError::Io {
        context: format!("persist-pack-file:{}", dest_path.display()),
        source: err.error,
    })?;

    if let Some(old_tier) = existing_tier {
        match old_tier {
            PackTier::Hot => {
                if let Some(old) = state.hot.remove(&key) {
                    state.hot_order.remove(&old.write_seq);
                    state.hot_bytes = state.hot_bytes.saturating_sub(old.size_bytes);
                    if target_tier != PackTier::Hot {
                        remove_file_if_present(&config.hot_dir.join(&old.file_name))?;
                    }
                }
            }
            PackTier::Cold => {
                if let Some(old) = state.cold.remove(&key) {
                    state.cold_order.remove(&old.write_seq);
                    state.cold_bytes = state.cold_bytes.saturating_sub(old.size_bytes);
                    if target_tier != PackTier::Cold
                        && let Some(cold_dir) = &config.cold_dir
                    {
                        remove_file_if_present(&cold_dir.join(&old.file_name))?;
                    }
                }
            }
        }
    }

    let entry = IndexEntry {
        file_name,
        entry_digest,
        write_seq,
        size_bytes: value_len,
        mutability,
    };
    match target_tier {
        PackTier::Hot => insert_hot_index(state, key, entry),
        PackTier::Cold => insert_cold_index(state, key, entry),
    }
    enforce_budgets(config, state)?;
    stats.sync_from(state);
    snapshot_tx.send_replace(Arc::new(build_pack_read_index(state)));
    if existing_tier.is_some() {
        Ok(CommitPutReply::Done(PutOutcome::UpdatedManifest {
            entry_digest,
            write_seq,
        }))
    } else {
        Ok(CommitPutReply::Done(PutOutcome::Inserted {
            entry_digest,
            write_seq,
        }))
    }
}

/// Write-once, integrity-verified, two-tier local pack store.
///
/// Mutable index and budget state are exclusively owned by a single-owner actor
/// thread behind a bounded command channel, while hot reads (`get`, `contains`,
/// `metadata`, `entry_path`) serve from immutable published snapshots and
/// `stats()` reads lock-free atomic counters.
pub struct TieredPackStore {
    config: TieredPackConfig,
    read_snapshot: watch::Receiver<Arc<PackReadIndex>>,
    stats: Arc<PackAtomicStats>,
    actor_tx: Option<std_mpsc::SyncSender<PackActorCommand>>,
    actor_thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for TieredPackStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TieredPackStore")
            .field("config", &self.config)
            .field("stats", &self.stats.snapshot())
            .finish_non_exhaustive()
    }
}

impl Drop for TieredPackStore {
    fn drop(&mut self) {
        self.actor_tx.take();
        if let Some(handle) = self.actor_thread.take() {
            let _ = handle.join();
        }
    }
}

impl TieredPackStore {
    /// Open or initialize a [`TieredPackStore`] from `config`, scanning any
    /// existing pack files and quarantining corrupt on-disk entries.
    pub fn open(config: TieredPackConfig) -> Result<Self, TieredPackError> {
        validate_pack_config(&config)?;
        fs::create_dir_all(&config.hot_dir).map_err(|source| TieredPackError::Io {
            context: format!("create-hot-dir:{}", config.hot_dir.display()),
            source,
        })?;
        if let Some(cold_dir) = &config.cold_dir {
            fs::create_dir_all(cold_dir).map_err(|source| TieredPackError::Io {
                context: format!("create-cold-dir:{}", cold_dir.display()),
                source,
            })?;
            let hot_canon = fs::canonicalize(&config.hot_dir).map_err(|source| TieredPackError::Io {
                context: format!("canonicalize-hot-dir:{}", config.hot_dir.display()),
                source,
            })?;
            let cold_canon = fs::canonicalize(cold_dir).map_err(|source| TieredPackError::Io {
                context: format!("canonicalize-cold-dir:{}", cold_dir.display()),
                source,
            })?;
            if hot_canon == cold_canon {
                return Err(TieredPackError::InvalidConfig(
                    "hot_dir and cold_dir must be distinct directories".to_string(),
                ));
            }
        }

        let mut state = PackState::default();
        scan_tier_dir(&config.hot_dir, PackTier::Hot, config.max_entry_bytes, &mut state)?;
        if let Some(cold_dir) = &config.cold_dir {
            scan_tier_dir(cold_dir, PackTier::Cold, config.max_entry_bytes, &mut state)?;
        }
        enforce_budgets(&config, &mut state)?;

        let stats = Arc::new(PackAtomicStats::default());
        stats.sync_from(&state);
        let initial_index = Arc::new(build_pack_read_index(&state));
        let (snapshot_tx, read_snapshot) = watch::channel(initial_index);
        let (actor_tx, actor_rx) = std_mpsc::sync_channel(PACK_ACTOR_CHANNEL_CAPACITY);

        let actor_config = config.clone();
        let actor_stats = Arc::clone(&stats);
        let actor_thread = thread::Builder::new()
            .name("crunch-pack-actor".to_string())
            .spawn(move || {
                run_pack_store_actor(actor_config, state, snapshot_tx, actor_stats, actor_rx);
            })
            .map_err(|source| TieredPackError::Io {
                context: "spawn-pack-actor".to_string(),
                source,
            })?;

        Ok(Self {
            config,
            read_snapshot,
            stats,
            actor_tx: Some(actor_tx),
            actor_thread: Some(actor_thread),
        })
    }

    /// Return the store configuration.
    pub fn config(&self) -> &TieredPackConfig {
        &self.config
    }

    fn actor_tx(&self) -> Result<&std_mpsc::SyncSender<PackActorCommand>, TieredPackError> {
        self.actor_tx.as_ref().ok_or_else(|| TieredPackError::Io {
            context: "pack-actor-channel".to_string(),
            source: std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pack store actor stopped"),
        })
    }

    /// Persist a key/value entry enforcing write-once immutability and tiered
    /// byte budgets.
    pub fn put(&self, key: &str, value: &[u8], mutability: Mutability) -> Result<PutOutcome, TieredPackError> {
        validate_key(key)?;
        let value_len = u64::try_from(value.len()).map_err(|_| TieredPackError::EntryTooLarge {
            actual_bytes: u64::MAX,
            max_bytes: self.config.max_entry_bytes,
        })?;
        if value_len > self.config.max_entry_bytes {
            return Err(TieredPackError::EntryTooLarge {
                actual_bytes: value_len,
                max_bytes: self.config.max_entry_bytes,
            });
        }

        let target_tier = if value_len <= self.config.hot_budget_bytes {
            Some(PackTier::Hot)
        } else if self.config.cold_dir.is_some() && value_len <= self.config.cold_budget_bytes {
            Some(PackTier::Cold)
        } else {
            None
        };

        let entry_digest = *blake3::hash(value).as_bytes();
        let file_name = pack_file_name(key);
        let tx = self.actor_tx()?;

        loop {
            let (prep_tx, prep_rx) = std_mpsc::sync_channel(1);
            tx.send(PackActorCommand::PreparePut {
                key: key.to_string(),
                entry_digest,
                mutability,
                target_tier,
                reply: prep_tx,
            })
            .map_err(|_| TieredPackError::Io {
                context: "pack-actor-prepare-send".to_string(),
                source: std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pack store actor stopped"),
            })?;
            let (write_seq, target_tier) = match prep_rx.recv().map_err(|_| TieredPackError::Io {
                context: "pack-actor-prepare-recv".to_string(),
                source: std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pack store actor dropped reply"),
            })? {
                PreparePutReply::Immediate(outcome) => return Ok(outcome),
                PreparePutReply::Proceed { write_seq, target_tier } => (write_seq, target_tier),
            };

            let target_dir = match target_tier {
                PackTier::Hot => &self.config.hot_dir,
                PackTier::Cold => {
                    self.config.cold_dir.as_ref().expect("cold_dir must be Some when target_tier is PackTier::Cold")
                }
            };
            let dest_path = target_dir.join(&file_name);

            // Encode, write temp file, and sync_data() OUTSIDE the pack actor so
            // concurrent reads and writes do not serialize on disk I/O.
            let encoded = encode_pack_entry(key, value, mutability, write_seq, entry_digest)?;
            let temp = write_and_sync_temp_file(target_dir, &dest_path, &encoded)?;

            let (commit_tx, commit_rx) = std_mpsc::sync_channel(1);
            tx.send(PackActorCommand::CommitPut {
                key: key.to_string(),
                file_name: file_name.clone(),
                entry_digest,
                write_seq,
                value_len,
                mutability,
                target_tier,
                dest_path,
                temp,
                reply: commit_tx,
            })
            .map_err(|_| TieredPackError::Io {
                context: "pack-actor-commit-send".to_string(),
                source: std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pack store actor stopped"),
            })?;

            match commit_rx.recv().map_err(|_| TieredPackError::Io {
                context: "pack-actor-commit-recv".to_string(),
                source: std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pack store actor dropped reply"),
            })?? {
                CommitPutReply::Done(outcome) => return Ok(outcome),
                CommitPutReply::Retry => continue,
            }
        }
    }

    /// Read and BLAKE3-verify a persisted entry from the hot or cold tier.
    ///
    /// Corrupt on-disk entries are removed from disk and index, incrementing
    /// `integrity_failures` and returning `Ok(None)`.
    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>, TieredPackError> {
        validate_key(key)?;
        const MAX_TIER_MOVE_RETRIES: usize = 4;

        for _ in 0..MAX_TIER_MOVE_RETRIES {
            let Some((tier, expected_digest, expected_write_seq, path)) = ({
                let snapshot = Arc::clone(&*self.read_snapshot.borrow());
                snapshot.get(key).and_then(|entry| {
                    let path = match entry.tier {
                        PackTier::Hot => self.config.hot_dir.join(entry.file_name.as_ref()),
                        PackTier::Cold => self.config.cold_dir.as_ref()?.join(entry.file_name.as_ref()),
                    };
                    Some((entry.tier, entry.entry_digest, entry.write_seq, path))
                })
            }) else {
                return Ok(None);
            };

            // Perform file read and BLAKE3 verification completely lock-free on caller thread.
            let max_file_bytes = max_pack_file_bytes(self.config.max_entry_bytes);
            match read_bounded_file(&path, max_file_bytes) {
                Ok(Some(raw)) => {
                    if let Ok(decoded) = decode_and_verify_pack_entry(&raw, self.config.max_entry_bytes)
                        && decoded.key == key
                        && decoded.entry_digest == expected_digest
                    {
                        return Ok(Some(decoded.value));
                    }
                }
                Ok(None) | Err(ReadBoundedError::TooLarge) => {}
                Err(ReadBoundedError::Io(source)) => {
                    return Err(TieredPackError::Io {
                        context: format!("read-pack-entry:{}", path.display()),
                        source,
                    });
                }
            }

            // Ask the single-owner actor to distinguish genuine corruption from a
            // concurrent tier demotion, manifest update, or eviction.
            let tx = self.actor_tx()?;
            let (q_tx, q_rx) = std_mpsc::sync_channel(1);
            tx.send(PackActorCommand::QuarantineIfUnchanged {
                key: key.to_string(),
                tier,
                expected_write_seq,
                expected_digest,
                path,
                reply: q_tx,
            })
            .map_err(|_| TieredPackError::Io {
                context: "pack-actor-quarantine-send".to_string(),
                source: std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pack store actor stopped"),
            })?;
            match q_rx.recv().map_err(|_| TieredPackError::Io {
                context: "pack-actor-quarantine-recv".to_string(),
                source: std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pack store actor dropped reply"),
            })? {
                QuarantineReply::Quarantined | QuarantineReply::Missing => return Ok(None),
                QuarantineReply::Retry => continue,
            }
        }

        Ok(None)
    }

    /// Check whether `key` is currently indexed in the store.
    pub fn contains(&self, key: &str) -> bool {
        self.metadata(key).is_some()
    }

    /// Return in-memory metadata for `key` without performing disk I/O.
    pub fn metadata(&self, key: &str) -> Option<EntryMetadata> {
        let snapshot = Arc::clone(&*self.read_snapshot.borrow());
        snapshot.get(key).map(|entry| EntryMetadata {
            tier: entry.tier,
            entry_digest: entry.entry_digest,
            write_seq: entry.write_seq,
            size_bytes: entry.size_bytes,
            mutability: entry.mutability,
        })
    }

    /// Return the current on-disk path for `key` if indexed in hot or cold tier.
    pub fn entry_path(&self, key: &str) -> Option<PathBuf> {
        let snapshot = Arc::clone(&*self.read_snapshot.borrow());
        let entry = snapshot.get(key)?;
        match entry.tier {
            PackTier::Hot => Some(self.config.hot_dir.join(entry.file_name.as_ref())),
            PackTier::Cold => self.config.cold_dir.as_ref().map(|dir| dir.join(entry.file_name.as_ref())),
        }
    }

    /// Snapshot current store occupancy and lifecycle counters.
    pub fn stats(&self) -> TieredPackStats {
        self.stats.snapshot()
    }
}

/// Backpressure policy when [`AsyncPutQueue`] exceeds its bounded entry or byte
/// limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutBackpressurePolicy {
    /// Persist synchronously to local [`TieredPackStore`] on the caller thread.
    SyncFallback,
    /// Fail closed with [`AsyncPutError::QueueFull`].
    RejectQueueFull,
}

/// Configuration for [`AsyncPutQueue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncPutQueueConfig {
    pub max_queued_entries: usize,
    pub max_queued_bytes: u64,
    pub worker_threads: usize,
    pub backpressure: PutBackpressurePolicy,
}

/// Optional asynchronous remote mirroring callback invoked by background
/// workers after local persistence succeeds.
pub type RemoteMirrorHook = Arc<dyn Fn(&str, &[u8]) -> Result<(), String> + Send + Sync>;

/// Outcome of [`AsyncPutQueue::enqueue_put`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueOutcome {
    /// Accepted into the non-blocking queue and immediately visible via `get()`.
    Queued { entry_digest: [u8; 32] },
    /// Queue was full under [`PutBackpressurePolicy::SyncFallback`]; persisted
    /// synchronously on the caller thread.
    PersistedSync(PutOutcome),
    /// Identical digest already pending or persisted; no additional write needed.
    IdempotentNoOp { entry_digest: [u8; 32] },
    /// Immutable key already exists with a different digest; original preserved.
    AlreadyPresentImmutable {
        existing_digest: [u8; 32],
        attempted_digest: [u8; 32],
    },
}

/// Point-in-time operational statistics for [`AsyncPutQueue`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AsyncPutQueueStats {
    pub queued_entries: usize,
    pub queued_bytes: u64,
    pub total_enqueued: u64,
    pub total_persisted: u64,
    pub sync_fallbacks: u64,
    pub rejected_full: u64,
    pub pending_read_hits: u64,
    pub persist_errors: u64,
    pub remote_mirror_ok: u64,
    pub remote_mirror_errors: u64,
}

/// Errors produced by [`AsyncPutQueue`].
#[derive(Debug, Error)]
pub enum AsyncPutError {
    #[error("invalid async put queue config: {0}")]
    InvalidConfig(String),
    #[error("invalid cache key: {0}")]
    InvalidKey(String),
    #[error("entry size {actual_bytes} exceeds max_entry_bytes {max_bytes}")]
    EntryTooLarge { actual_bytes: u64, max_bytes: u64 },
    #[error("async put queue full (queued_entries={queued_entries}, queued_bytes={queued_bytes})")]
    QueueFull { queued_entries: usize, queued_bytes: u64 },
    #[error("async put queue is shut down")]
    Shutdown,
    #[error("pack store error: {0}")]
    Store(#[from] TieredPackError),
    #[error("failed to spawn worker thread: {0}")]
    WorkerSpawn(#[source] std::io::Error),
}

#[derive(Debug, Clone)]
struct PendingSnapshotEntry {
    value: Arc<[u8]>,
    entry_digest: [u8; 32],
}

type PendingReadIndex = HashMap<Arc<str>, PendingSnapshotEntry>;

#[derive(Debug, Default)]
struct QueueAtomicStats {
    queued_entries: AtomicUsize,
    queued_bytes: AtomicU64,
    total_enqueued: AtomicU64,
    total_persisted: AtomicU64,
    sync_fallbacks: AtomicU64,
    rejected_full: AtomicU64,
    pending_read_hits: AtomicU64,
    persist_errors: AtomicU64,
    remote_mirror_ok: AtomicU64,
    remote_mirror_errors: AtomicU64,
}

impl QueueAtomicStats {
    fn snapshot(&self) -> AsyncPutQueueStats {
        AsyncPutQueueStats {
            queued_entries: self.queued_entries.load(AtomicOrdering::Acquire),
            queued_bytes: self.queued_bytes.load(AtomicOrdering::Acquire),
            total_enqueued: self.total_enqueued.load(AtomicOrdering::Acquire),
            total_persisted: self.total_persisted.load(AtomicOrdering::Acquire),
            sync_fallbacks: self.sync_fallbacks.load(AtomicOrdering::Acquire),
            rejected_full: self.rejected_full.load(AtomicOrdering::Acquire),
            pending_read_hits: self.pending_read_hits.load(AtomicOrdering::Acquire),
            persist_errors: self.persist_errors.load(AtomicOrdering::Acquire),
            remote_mirror_ok: self.remote_mirror_ok.load(AtomicOrdering::Acquire),
            remote_mirror_errors: self.remote_mirror_errors.load(AtomicOrdering::Acquire),
        }
    }
}

#[derive(Debug, Clone)]
struct PendingEntry {
    seq: u64,
    value: Arc<[u8]>,
    entry_digest: [u8; 32],
    mutability: Mutability,
}

#[derive(Debug)]
struct QueuedJob {
    seq: u64,
    key: String,
    value: Arc<[u8]>,
    size_bytes: u64,
    mutability: Mutability,
}

#[derive(Debug, Default)]
struct QueueState {
    pending: HashMap<String, PendingEntry>,
    queue: VecDeque<QueuedJob>,
    in_flight_keys: HashSet<String>,
    in_flight_seqs: BTreeSet<u64>,
    next_seq: u64,
    queued_entries: usize,
    queued_bytes: u64,
    shutting_down: bool,
}

enum EnqueueDecision {
    Immediate(EnqueueOutcome),
    ProceedSyncFallback { seq: u64 },
    WaitKeyFree(std_mpsc::Receiver<()>),
}

enum SyncFallbackDecision {
    Immediate(EnqueueOutcome),
    Proceed { seq: u64 },
    WaitAgain(std_mpsc::Receiver<()>),
}

#[derive(Debug, Clone, Copy)]
enum LocalPersistOutcome {
    Persisted,
    NoOp,
    Error,
}

enum QueueActorCommand {
    Enqueue {
        key: String,
        value: Arc<[u8]>,
        value_len: u64,
        entry_digest: [u8; 32],
        mutability: Mutability,
        reply: std_mpsc::SyncSender<Result<EnqueueDecision, AsyncPutError>>,
    },
    BeginSyncFallback {
        key: String,
        value: Arc<[u8]>,
        entry_digest: [u8; 32],
        mutability: Mutability,
        reply: std_mpsc::SyncSender<Result<SyncFallbackDecision, AsyncPutError>>,
    },
    RequestJob {
        reply: std_mpsc::SyncSender<Option<QueuedJob>>,
    },
    WorkerLocalPersistDone {
        key: String,
        seq: u64,
        size_bytes: u64,
        outcome: LocalPersistOutcome,
        finish_now: bool,
        ack: std_mpsc::SyncSender<()>,
    },
    SyncLocalPersistDone {
        key: String,
        seq: u64,
        outcome: LocalPersistOutcome,
        finish_now: bool,
        ack: std_mpsc::SyncSender<()>,
    },
    MirrorDone {
        key: String,
        seq: u64,
        succeeded: bool,
        ack: std_mpsc::SyncSender<()>,
    },
    AbortInFlight {
        key: String,
        seq: u64,
        pending_active: bool,
        queued_size_bytes: Option<u64>,
    },
    WorkerExited,
    Flush {
        reply: std_mpsc::SyncSender<()>,
    },
    Shutdown {
        reply: std_mpsc::SyncSender<()>,
    },
}

fn build_pending_snapshot(state: &QueueState) -> PendingReadIndex {
    let mut snapshot = HashMap::with_capacity(state.pending.len());
    for (key, entry) in &state.pending {
        snapshot.insert(Arc::from(key.as_str()), PendingSnapshotEntry {
            value: Arc::clone(&entry.value),
            entry_digest: entry.entry_digest,
        });
    }
    snapshot
}

/// Non-blocking asynchronous PUT queue with read-your-writes coherence backed
/// by a [`TieredPackStore`] and an optional asynchronous [`RemoteMirrorHook`].
///
/// Mutable queue, pending, and worker lifecycle state are owned exclusively by
/// a single-owner coordinator actor thread; hot `get()` checks an immutable
/// published pending snapshot and `stats()` reads lock-free atomic counters.
pub struct AsyncPutQueue {
    store: Arc<TieredPackStore>,
    config: AsyncPutQueueConfig,
    remote_mirror: Option<RemoteMirrorHook>,
    pending_snapshot: watch::Receiver<Arc<PendingReadIndex>>,
    stats: Arc<QueueAtomicStats>,
    actor_tx: Option<std_mpsc::SyncSender<QueueActorCommand>>,
    actor_thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for AsyncPutQueue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AsyncPutQueue")
            .field("config", &self.config)
            .field("has_remote_mirror", &self.remote_mirror.is_some())
            .field("stats", &self.stats.snapshot())
            .finish_non_exhaustive()
    }
}

impl AsyncPutQueue {
    /// Create a new [`AsyncPutQueue`] backed by `store` without a remote mirror
    /// hook.
    pub fn new(store: Arc<TieredPackStore>, config: AsyncPutQueueConfig) -> Result<Self, AsyncPutError> {
        Self::create(store, config, None)
    }

    /// Create a new [`AsyncPutQueue`] with an asynchronous [`RemoteMirrorHook`]
    /// invoked by background workers after local persistence succeeds.
    pub fn with_remote_mirror(
        store: Arc<TieredPackStore>,
        config: AsyncPutQueueConfig,
        remote_mirror: RemoteMirrorHook,
    ) -> Result<Self, AsyncPutError> {
        Self::create(store, config, Some(remote_mirror))
    }

    fn create(
        store: Arc<TieredPackStore>,
        config: AsyncPutQueueConfig,
        remote_mirror: Option<RemoteMirrorHook>,
    ) -> Result<Self, AsyncPutError> {
        validate_queue_config(&config)?;
        let (pending_tx, pending_snapshot) = watch::channel(Arc::new(PendingReadIndex::new()));
        let stats = Arc::new(QueueAtomicStats::default());
        let (actor_tx, actor_rx) = std_mpsc::sync_channel(QUEUE_ACTOR_CHANNEL_CAPACITY);
        let (startup_tx, startup_rx) = std_mpsc::sync_channel(1);

        let worker_actor_tx = actor_tx.clone();
        let actor_store = Arc::clone(&store);
        let actor_config = config.clone();
        let actor_mirror = remote_mirror.clone();
        let actor_stats = Arc::clone(&stats);

        let actor_thread = thread::Builder::new()
            .name("crunch-async-put-actor".to_string())
            .spawn(move || {
                run_queue_coordinator_actor(
                    actor_store,
                    actor_config,
                    actor_mirror,
                    pending_tx,
                    actor_stats,
                    worker_actor_tx,
                    actor_rx,
                    startup_tx,
                );
            })
            .map_err(AsyncPutError::WorkerSpawn)?;

        match startup_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                store,
                config,
                remote_mirror,
                pending_snapshot,
                stats,
                actor_tx: Some(actor_tx),
                actor_thread: Some(actor_thread),
            }),
            Ok(Err(source)) => {
                drop(actor_tx);
                let _ = actor_thread.join();
                Err(AsyncPutError::WorkerSpawn(source))
            }
            Err(_) => {
                drop(actor_tx);
                let _ = actor_thread.join();
                Err(AsyncPutError::WorkerSpawn(std::io::Error::other(
                    "async put coordinator actor exited before startup completed",
                )))
            }
        }
    }

    /// Return the underlying [`TieredPackStore`].
    pub fn store(&self) -> &Arc<TieredPackStore> {
        &self.store
    }

    /// Return the queue configuration.
    pub fn config(&self) -> &AsyncPutQueueConfig {
        &self.config
    }

    /// Enqueue a cache entry for asynchronous background persistence.
    ///
    /// Returns immediately once inserted into the coherent pending table unless
    /// the queue bounds are exceeded under [`PutBackpressurePolicy::SyncFallback`].
    pub fn enqueue_put(
        &self,
        key: impl Into<String>,
        value: Vec<u8>,
        mutability: Mutability,
    ) -> Result<EnqueueOutcome, AsyncPutError> {
        let key = key.into();
        validate_key(&key).map_err(|err| AsyncPutError::InvalidKey(err.to_string()))?;
        let max_entry_bytes = self.store.config().max_entry_bytes;
        let value_len = u64::try_from(value.len()).map_err(|_| AsyncPutError::EntryTooLarge {
            actual_bytes: u64::MAX,
            max_bytes: max_entry_bytes,
        })?;
        if value_len > max_entry_bytes {
            return Err(AsyncPutError::EntryTooLarge {
                actual_bytes: value_len,
                max_bytes: max_entry_bytes,
            });
        }

        let Some(tx) = &self.actor_tx else {
            return Err(AsyncPutError::Shutdown);
        };

        let entry_digest = *blake3::hash(&value).as_bytes();
        let value: Arc<[u8]> = Arc::from(value);

        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        tx.send(QueueActorCommand::Enqueue {
            key: key.clone(),
            value: Arc::clone(&value),
            value_len,
            entry_digest,
            mutability,
            reply: reply_tx,
        })
        .map_err(|_| AsyncPutError::Shutdown)?;

        let seq = match reply_rx.recv().map_err(|_| AsyncPutError::Shutdown)?? {
            EnqueueDecision::Immediate(outcome) => return Ok(outcome),
            EnqueueDecision::ProceedSyncFallback { seq } => seq,
            EnqueueDecision::WaitKeyFree(mut wait_rx) => loop {
                let _ = wait_rx.recv();
                let (retry_tx, retry_rx) = std_mpsc::sync_channel(1);
                tx.send(QueueActorCommand::BeginSyncFallback {
                    key: key.clone(),
                    value: Arc::clone(&value),
                    entry_digest,
                    mutability,
                    reply: retry_tx,
                })
                .map_err(|_| AsyncPutError::Shutdown)?;
                match retry_rx.recv().map_err(|_| AsyncPutError::Shutdown)?? {
                    SyncFallbackDecision::Immediate(outcome) => return Ok(outcome),
                    SyncFallbackDecision::Proceed { seq } => break seq,
                    SyncFallbackDecision::WaitAgain(next_rx) => wait_rx = next_rx,
                }
            },
        };

        // Execute SyncFallback persistence + optional remote mirror OUTSIDE the actor
        // while keeping `in_flight_keys` and `in_flight_seqs` armed until completion.
        let mut in_flight = ActorInFlightGuard::new(tx.clone(), key.clone(), seq, true, None);
        let put_result = self.store.put(&key, &value, mutability);

        let (outcome_kind, finish_now, result_outcome) = match put_result {
            Ok(outcome) => {
                let should_mirror = matches!(outcome, PutOutcome::Inserted { .. } | PutOutcome::UpdatedManifest { .. });
                let kind = if should_mirror {
                    LocalPersistOutcome::Persisted
                } else {
                    LocalPersistOutcome::NoOp
                };
                let finish_now = !should_mirror || self.remote_mirror.is_none();
                (kind, finish_now, Ok(outcome))
            }
            Err(err) => (LocalPersistOutcome::Error, true, Err(AsyncPutError::Store(err))),
        };

        let (ack_tx, ack_rx) = std_mpsc::sync_channel(1);
        let _ = tx.send(QueueActorCommand::SyncLocalPersistDone {
            key: key.clone(),
            seq,
            outcome: outcome_kind,
            finish_now,
            ack: ack_tx,
        });
        let _ = ack_rx.recv();
        in_flight.pending_active = false;
        if finish_now {
            in_flight.active = false;
            return result_outcome.map(EnqueueOutcome::PersistedSync);
        }

        let outcome = result_outcome.expect("finish_now is false only when put_result is Ok");
        let mirror_succeeded = if let Some(hook) = &self.remote_mirror {
            matches!(catch_unwind(AssertUnwindSafe(|| hook(&key, &value))), Ok(Ok(())))
        } else {
            false
        };
        let (mirror_ack_tx, mirror_ack_rx) = std_mpsc::sync_channel(1);
        let _ = tx.send(QueueActorCommand::MirrorDone {
            key,
            seq,
            succeeded: mirror_succeeded,
            ack: mirror_ack_tx,
        });
        let _ = mirror_ack_rx.recv();
        in_flight.active = false;
        Ok(EnqueueOutcome::PersistedSync(outcome))
    }

    /// Read a value with read-your-writes coherence: checks the immutable
    /// published pending snapshot first (verifying BLAKE3 digest lock-free)
    /// before falling through to [`TieredPackStore::get`].
    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>, AsyncPutError> {
        validate_key(key).map_err(|err| AsyncPutError::InvalidKey(err.to_string()))?;
        let pending_hit = {
            let snapshot = Arc::clone(&*self.pending_snapshot.borrow());
            snapshot.get(key).map(|entry| (Arc::clone(&entry.value), entry.entry_digest))
        };
        if let Some((value, expected_digest)) = pending_hit {
            let actual_digest = *blake3::hash(&value).as_bytes();
            if actual_digest == expected_digest {
                let bytes = value.to_vec();
                self.stats.pending_read_hits.fetch_add(1, AtomicOrdering::Relaxed);
                return Ok(Some(bytes));
            }
        }
        self.store.get(key).map_err(AsyncPutError::Store)
    }

    /// Block until all entries enqueued prior to this call finish persisting
    /// (including their asynchronous remote mirror hooks).
    pub fn flush(&self) {
        let Some(tx) = &self.actor_tx else {
            return;
        };
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        if tx.send(QueueActorCommand::Flush { reply: reply_tx }).is_ok() {
            let _ = reply_rx.recv();
        }
    }

    /// Drain all queued writes cleanly and join every background worker thread.
    ///
    /// Safe to invoke more than once.
    pub fn shutdown(&self) {
        let Some(tx) = &self.actor_tx else {
            return;
        };
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        if tx.send(QueueActorCommand::Shutdown { reply: reply_tx }).is_ok() {
            let _ = reply_rx.recv();
        }
    }

    /// Snapshot current queue depth and operational counters lock-free.
    pub fn stats(&self) -> AsyncPutQueueStats {
        self.stats.snapshot()
    }
}

impl Drop for AsyncPutQueue {
    fn drop(&mut self) {
        self.shutdown();
        self.actor_tx.take();
        if let Some(handle) = self.actor_thread.take() {
            let _ = handle.join();
        }
    }
}

fn check_existing_coherence(
    state: &QueueState,
    store: &TieredPackStore,
    key: &str,
    attempted_digest: [u8; 32],
    mutability: Mutability,
) -> Option<EnqueueOutcome> {
    if let Some(pending) = state.pending.get(key) {
        if pending.entry_digest == attempted_digest {
            return Some(EnqueueOutcome::IdempotentNoOp {
                entry_digest: attempted_digest,
            });
        }
        if pending.mutability == Mutability::Immutable || mutability == Mutability::Immutable {
            return Some(EnqueueOutcome::AlreadyPresentImmutable {
                existing_digest: pending.entry_digest,
                attempted_digest,
            });
        }
        return None;
    }

    if let Some(existing) = store.metadata(key) {
        if existing.entry_digest == attempted_digest {
            return Some(EnqueueOutcome::IdempotentNoOp {
                entry_digest: attempted_digest,
            });
        }
        if existing.mutability == Mutability::Immutable || mutability == Mutability::Immutable {
            return Some(EnqueueOutcome::AlreadyPresentImmutable {
                existing_digest: existing.entry_digest,
                attempted_digest,
            });
        }
    }

    None
}

fn has_work_up_to(state: &QueueState, barrier_seq: u64) -> bool {
    let queued_pending = state.queue.iter().any(|job| job.seq <= barrier_seq);
    let in_flight_pending = state.in_flight_seqs.iter().any(|&seq| seq <= barrier_seq);
    queued_pending || in_flight_pending
}

fn pop_next_runnable_job(state: &mut QueueState) -> Option<QueuedJob> {
    let idx = state.queue.iter().position(|job| !state.in_flight_keys.contains(&job.key))?;
    let job = state.queue.remove(idx)?;
    state.in_flight_keys.insert(job.key.clone());
    state.in_flight_seqs.insert(job.seq);
    Some(job)
}

struct ActorInFlightGuard {
    actor_tx: std_mpsc::SyncSender<QueueActorCommand>,
    key: String,
    seq: u64,
    pending_active: bool,
    queued_size_bytes: Option<u64>,
    active: bool,
}

impl ActorInFlightGuard {
    fn new(
        actor_tx: std_mpsc::SyncSender<QueueActorCommand>,
        key: String,
        seq: u64,
        pending_active: bool,
        queued_size_bytes: Option<u64>,
    ) -> Self {
        Self {
            actor_tx,
            key,
            seq,
            pending_active,
            queued_size_bytes,
            active: true,
        }
    }
}

impl Drop for ActorInFlightGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = self.actor_tx.send(QueueActorCommand::AbortInFlight {
                key: std::mem::take(&mut self.key),
                seq: self.seq,
                pending_active: self.pending_active,
                queued_size_bytes: self.queued_size_bytes.take(),
            });
            self.active = false;
        }
    }
}

struct WorkerExitGuard {
    actor_tx: std_mpsc::SyncSender<QueueActorCommand>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        let _ = self.actor_tx.send(QueueActorCommand::WorkerExited);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_queue_coordinator_actor(
    store: Arc<TieredPackStore>,
    config: AsyncPutQueueConfig,
    remote_mirror: Option<RemoteMirrorHook>,
    pending_tx: watch::Sender<Arc<PendingReadIndex>>,
    stats: Arc<QueueAtomicStats>,
    worker_actor_tx: std_mpsc::SyncSender<QueueActorCommand>,
    cmd_rx: std_mpsc::Receiver<QueueActorCommand>,
    startup_tx: std_mpsc::SyncSender<Result<(), std::io::Error>>,
) {
    let mut worker_handles = Vec::with_capacity(config.worker_threads);
    for index in 0..config.worker_threads {
        let w_tx = worker_actor_tx.clone();
        let w_store = Arc::clone(&store);
        let w_mirror = remote_mirror.clone();
        let builder = thread::Builder::new().name(format!("crunch-async-put-{index}"));
        match builder.spawn(move || worker_loop(w_tx, w_store, w_mirror)) {
            Ok(handle) => worker_handles.push(handle),
            Err(source) => {
                // Drain any already-spawned workers cleanly before reporting error.
                let mut remaining = worker_handles.len();
                while remaining > 0 {
                    match cmd_rx.recv() {
                        Ok(QueueActorCommand::RequestJob { reply }) => {
                            let _ = reply.try_send(None);
                        }
                        Ok(QueueActorCommand::WorkerExited) => {
                            remaining = remaining.saturating_sub(1);
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                for handle in worker_handles {
                    let _ = handle.join();
                }
                let _ = startup_tx.try_send(Err(source));
                return;
            }
        }
    }
    // Drop the extra sender clone held by the coordinator so channel disconnection
    // still triggers cleanly when AsyncPutQueue drops.
    drop(worker_actor_tx);
    let _ = startup_tx.try_send(Ok(()));

    let mut state = QueueState::default();
    let mut idle_workers: VecDeque<std_mpsc::SyncSender<Option<QueuedJob>>> = VecDeque::new();
    let mut flush_waiters: Vec<(u64, std_mpsc::SyncSender<()>)> = Vec::new();
    let mut key_waiters: HashMap<String, Vec<std_mpsc::SyncSender<()>>> = HashMap::new();
    let mut shutdown_waiters: Vec<std_mpsc::SyncSender<()>> = Vec::new();
    let mut active_workers = worker_handles.len();

    let wake_flush_waiters = |state: &QueueState, flush_waiters: &mut Vec<(u64, std_mpsc::SyncSender<()>)>| {
        let mut remaining = Vec::new();
        for (barrier_seq, reply) in flush_waiters.drain(..) {
            if !has_work_up_to(state, barrier_seq) {
                let _ = reply.try_send(());
            } else {
                remaining.push((barrier_seq, reply));
            }
        }
        *flush_waiters = remaining;
    };

    let wake_key_waiters = |key: &str, key_waiters: &mut HashMap<String, Vec<std_mpsc::SyncSender<()>>>| {
        if let Some(waiters) = key_waiters.remove(key) {
            for waiter in waiters {
                let _ = waiter.try_send(());
            }
        }
    };

    let dispatch_or_stop_workers =
        |state: &mut QueueState, idle_workers: &mut VecDeque<std_mpsc::SyncSender<Option<QueuedJob>>>| {
            while !idle_workers.is_empty() {
                if let Some(job) = pop_next_runnable_job(state) {
                    if let Some(worker_reply) = idle_workers.pop_front() {
                        let _ = worker_reply.try_send(Some(job));
                    }
                } else {
                    break;
                }
            }
            if state.shutting_down && state.queue.is_empty() {
                while let Some(worker_reply) = idle_workers.pop_front() {
                    let _ = worker_reply.try_send(None);
                }
            }
        };

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            QueueActorCommand::Enqueue {
                key,
                value,
                value_len,
                entry_digest,
                mutability,
                reply,
            } => {
                if state.shutting_down {
                    let _ = reply.try_send(Err(AsyncPutError::Shutdown));
                    continue;
                }
                if let Some(outcome) = check_existing_coherence(&state, &store, &key, entry_digest, mutability) {
                    let _ = reply.try_send(Ok(EnqueueDecision::Immediate(outcome)));
                    continue;
                }

                let would_exceed_entries = state.queued_entries.saturating_add(1) > config.max_queued_entries;
                let would_exceed_bytes = state.queued_bytes.saturating_add(value_len) > config.max_queued_bytes;

                if would_exceed_entries || would_exceed_bytes {
                    match config.backpressure {
                        PutBackpressurePolicy::RejectQueueFull => {
                            stats.rejected_full.fetch_add(1, AtomicOrdering::Release);
                            let _ = reply.try_send(Err(AsyncPutError::QueueFull {
                                queued_entries: state.queued_entries,
                                queued_bytes: state.queued_bytes,
                            }));
                        }
                        PutBackpressurePolicy::SyncFallback => {
                            if state.pending.contains_key(&key) || state.in_flight_keys.contains(&key) {
                                let (wait_tx, wait_rx) = std_mpsc::sync_channel(1);
                                key_waiters.entry(key).or_default().push(wait_tx);
                                let _ = reply.try_send(Ok(EnqueueDecision::WaitKeyFree(wait_rx)));
                            } else {
                                state.next_seq = state.next_seq.saturating_add(1);
                                let seq = state.next_seq;
                                state.in_flight_keys.insert(key.clone());
                                state.in_flight_seqs.insert(seq);
                                state.pending.insert(key, PendingEntry {
                                    seq,
                                    value,
                                    entry_digest,
                                    mutability,
                                });
                                pending_tx.send_replace(Arc::new(build_pending_snapshot(&state)));
                                let _ = reply.try_send(Ok(EnqueueDecision::ProceedSyncFallback { seq }));
                            }
                        }
                    }
                    continue;
                }

                state.next_seq = state.next_seq.saturating_add(1);
                let seq = state.next_seq;
                state.pending.insert(key.clone(), PendingEntry {
                    seq,
                    value: Arc::clone(&value),
                    entry_digest,
                    mutability,
                });
                state.queue.push_back(QueuedJob {
                    seq,
                    key,
                    value,
                    size_bytes: value_len,
                    mutability,
                });
                state.queued_entries = state.queued_entries.saturating_add(1);
                state.queued_bytes = state.queued_bytes.saturating_add(value_len);
                stats.queued_entries.store(state.queued_entries, AtomicOrdering::Release);
                stats.queued_bytes.store(state.queued_bytes, AtomicOrdering::Release);
                stats.total_enqueued.fetch_add(1, AtomicOrdering::Release);
                pending_tx.send_replace(Arc::new(build_pending_snapshot(&state)));

                dispatch_or_stop_workers(&mut state, &mut idle_workers);
                let _ = reply.try_send(Ok(EnqueueDecision::Immediate(EnqueueOutcome::Queued { entry_digest })));
            }
            QueueActorCommand::BeginSyncFallback {
                key,
                value,
                entry_digest,
                mutability,
                reply,
            } => {
                if state.shutting_down {
                    let _ = reply.try_send(Err(AsyncPutError::Shutdown));
                    continue;
                }
                if state.pending.contains_key(&key) || state.in_flight_keys.contains(&key) {
                    let (wait_tx, wait_rx) = std_mpsc::sync_channel(1);
                    key_waiters.entry(key).or_default().push(wait_tx);
                    let _ = reply.try_send(Ok(SyncFallbackDecision::WaitAgain(wait_rx)));
                    continue;
                }
                if let Some(outcome) = check_existing_coherence(&state, &store, &key, entry_digest, mutability) {
                    let _ = reply.try_send(Ok(SyncFallbackDecision::Immediate(outcome)));
                    continue;
                }
                state.next_seq = state.next_seq.saturating_add(1);
                let seq = state.next_seq;
                state.in_flight_keys.insert(key.clone());
                state.in_flight_seqs.insert(seq);
                state.pending.insert(key, PendingEntry {
                    seq,
                    value,
                    entry_digest,
                    mutability,
                });
                pending_tx.send_replace(Arc::new(build_pending_snapshot(&state)));
                let _ = reply.try_send(Ok(SyncFallbackDecision::Proceed { seq }));
            }
            QueueActorCommand::RequestJob { reply } => {
                idle_workers.push_back(reply);
                dispatch_or_stop_workers(&mut state, &mut idle_workers);
            }
            QueueActorCommand::WorkerLocalPersistDone {
                key,
                seq,
                size_bytes,
                outcome,
                finish_now,
                ack,
            } => {
                if state.pending.get(&key).is_some_and(|entry| entry.seq == seq) {
                    state.pending.remove(&key);
                    pending_tx.send_replace(Arc::new(build_pending_snapshot(&state)));
                }
                state.queued_entries = state.queued_entries.saturating_sub(1);
                state.queued_bytes = state.queued_bytes.saturating_sub(size_bytes);
                stats.queued_entries.store(state.queued_entries, AtomicOrdering::Release);
                stats.queued_bytes.store(state.queued_bytes, AtomicOrdering::Release);
                match outcome {
                    LocalPersistOutcome::Persisted => {
                        stats.total_persisted.fetch_add(1, AtomicOrdering::Release);
                    }
                    LocalPersistOutcome::NoOp => {}
                    LocalPersistOutcome::Error => {
                        stats.persist_errors.fetch_add(1, AtomicOrdering::Release);
                    }
                }
                if finish_now {
                    state.in_flight_keys.remove(&key);
                    state.in_flight_seqs.remove(&seq);
                    wake_key_waiters(&key, &mut key_waiters);
                    wake_flush_waiters(&state, &mut flush_waiters);
                    dispatch_or_stop_workers(&mut state, &mut idle_workers);
                }
                let _ = ack.try_send(());
            }
            QueueActorCommand::SyncLocalPersistDone {
                key,
                seq,
                outcome,
                finish_now,
                ack,
            } => {
                if state.pending.get(&key).is_some_and(|entry| entry.seq == seq) {
                    state.pending.remove(&key);
                    pending_tx.send_replace(Arc::new(build_pending_snapshot(&state)));
                }
                stats.sync_fallbacks.fetch_add(1, AtomicOrdering::Release);
                match outcome {
                    LocalPersistOutcome::Persisted => {
                        stats.total_persisted.fetch_add(1, AtomicOrdering::Release);
                    }
                    LocalPersistOutcome::NoOp => {}
                    LocalPersistOutcome::Error => {
                        stats.persist_errors.fetch_add(1, AtomicOrdering::Release);
                    }
                }
                if finish_now {
                    state.in_flight_keys.remove(&key);
                    state.in_flight_seqs.remove(&seq);
                    wake_key_waiters(&key, &mut key_waiters);
                    wake_flush_waiters(&state, &mut flush_waiters);
                    dispatch_or_stop_workers(&mut state, &mut idle_workers);
                }
                let _ = ack.try_send(());
            }
            QueueActorCommand::MirrorDone {
                key,
                seq,
                succeeded,
                ack,
            } => {
                if succeeded {
                    stats.remote_mirror_ok.fetch_add(1, AtomicOrdering::Release);
                } else {
                    stats.remote_mirror_errors.fetch_add(1, AtomicOrdering::Release);
                }
                state.in_flight_keys.remove(&key);
                state.in_flight_seqs.remove(&seq);
                wake_key_waiters(&key, &mut key_waiters);
                wake_flush_waiters(&state, &mut flush_waiters);
                dispatch_or_stop_workers(&mut state, &mut idle_workers);
                let _ = ack.try_send(());
            }
            QueueActorCommand::AbortInFlight {
                key,
                seq,
                pending_active,
                queued_size_bytes,
            } => {
                if pending_active && state.pending.get(&key).is_some_and(|entry| entry.seq == seq) {
                    state.pending.remove(&key);
                    pending_tx.send_replace(Arc::new(build_pending_snapshot(&state)));
                }
                if let Some(size_bytes) = queued_size_bytes {
                    state.queued_entries = state.queued_entries.saturating_sub(1);
                    state.queued_bytes = state.queued_bytes.saturating_sub(size_bytes);
                    stats.queued_entries.store(state.queued_entries, AtomicOrdering::Release);
                    stats.queued_bytes.store(state.queued_bytes, AtomicOrdering::Release);
                }
                state.in_flight_keys.remove(&key);
                state.in_flight_seqs.remove(&seq);
                wake_key_waiters(&key, &mut key_waiters);
                wake_flush_waiters(&state, &mut flush_waiters);
                dispatch_or_stop_workers(&mut state, &mut idle_workers);
            }
            QueueActorCommand::WorkerExited => {
                active_workers = active_workers.saturating_sub(1);
                if state.shutting_down && state.queue.is_empty() && active_workers == 0 {
                    break;
                }
            }
            QueueActorCommand::Flush { reply } => {
                let barrier_seq = state.next_seq;
                if !has_work_up_to(&state, barrier_seq) {
                    let _ = reply.try_send(());
                } else {
                    flush_waiters.push((barrier_seq, reply));
                }
            }
            QueueActorCommand::Shutdown { reply } => {
                state.shutting_down = true;
                shutdown_waiters.push(reply);
                for (_, waiters) in key_waiters.drain() {
                    for waiter in waiters {
                        let _ = waiter.try_send(());
                    }
                }
                dispatch_or_stop_workers(&mut state, &mut idle_workers);
                if state.queue.is_empty() && active_workers == 0 {
                    break;
                }
            }
        }
    }

    for handle in worker_handles {
        let _ = handle.join();
    }
    for (_, reply) in flush_waiters.drain(..) {
        let _ = reply.try_send(());
    }
    for reply in shutdown_waiters.drain(..) {
        let _ = reply.try_send(());
    }
}

fn worker_loop(
    actor_tx: std_mpsc::SyncSender<QueueActorCommand>,
    store: Arc<TieredPackStore>,
    remote_mirror: Option<RemoteMirrorHook>,
) {
    let _exit_guard = WorkerExitGuard {
        actor_tx: actor_tx.clone(),
    };
    loop {
        let (job_tx, job_rx) = std_mpsc::sync_channel(1);
        if actor_tx.send(QueueActorCommand::RequestJob { reply: job_tx }).is_err() {
            return;
        }
        let Ok(Some(job)) = job_rx.recv() else {
            return;
        };

        let mut in_flight =
            ActorInFlightGuard::new(actor_tx.clone(), job.key.clone(), job.seq, true, Some(job.size_bytes));
        let put_result = store.put(&job.key, &job.value, job.mutability);

        // Release queued_entries / queued_bytes and remove `pending` immediately after
        // local TieredPackStore::put finishes — BEFORE slow RemoteMirrorHook I/O!
        let (outcome_kind, should_mirror) = match put_result {
            Ok(PutOutcome::Inserted { .. } | PutOutcome::UpdatedManifest { .. }) => {
                (LocalPersistOutcome::Persisted, remote_mirror.is_some())
            }
            Ok(
                PutOutcome::IdempotentNoOp { .. }
                | PutOutcome::AlreadyPresentImmutable { .. }
                | PutOutcome::SkippedExceedsBudget,
            ) => (LocalPersistOutcome::NoOp, false),
            Err(_) => (LocalPersistOutcome::Error, false),
        };

        let (ack_tx, ack_rx) = std_mpsc::sync_channel(1);
        let _ = actor_tx.send(QueueActorCommand::WorkerLocalPersistDone {
            key: job.key.clone(),
            seq: job.seq,
            size_bytes: job.size_bytes,
            outcome: outcome_kind,
            finish_now: !should_mirror,
            ack: ack_tx,
        });
        let _ = ack_rx.recv();
        in_flight.pending_active = false;
        in_flight.queued_size_bytes = None;
        if !should_mirror {
            in_flight.active = false;
            continue;
        }

        let mirror_succeeded = if let Some(hook) = &remote_mirror {
            matches!(catch_unwind(AssertUnwindSafe(|| hook(&job.key, &job.value))), Ok(Ok(())))
        } else {
            false
        };
        let (mirror_ack_tx, mirror_ack_rx) = std_mpsc::sync_channel(1);
        let _ = actor_tx.send(QueueActorCommand::MirrorDone {
            key: job.key,
            seq: job.seq,
            succeeded: mirror_succeeded,
            ack: mirror_ack_tx,
        });
        let _ = mirror_ack_rx.recv();
        in_flight.active = false;
    }
}

fn validate_pack_config(config: &TieredPackConfig) -> Result<(), TieredPackError> {
    if config.hot_dir.as_os_str().is_empty() {
        return Err(TieredPackError::InvalidConfig("hot_dir must not be empty".to_string()));
    }
    if let Some(cold_dir) = &config.cold_dir
        && cold_dir.as_os_str().is_empty()
    {
        return Err(TieredPackError::InvalidConfig("cold_dir must not be empty".to_string()));
    }
    if config.max_entry_bytes == 0 {
        return Err(TieredPackError::InvalidConfig("max_entry_bytes must be greater than zero".to_string()));
    }
    Ok(())
}

fn validate_queue_config(config: &AsyncPutQueueConfig) -> Result<(), AsyncPutError> {
    if config.worker_threads == 0 || config.worker_threads > MAX_WORKER_THREADS {
        return Err(AsyncPutError::InvalidConfig(format!(
            "worker_threads must be in 1..={MAX_WORKER_THREADS}, got {}",
            config.worker_threads
        )));
    }
    Ok(())
}

fn validate_key(key: &str) -> Result<(), TieredPackError> {
    if key.is_empty() {
        return Err(TieredPackError::InvalidKey("key must not be empty".to_string()));
    }
    if key.len() > MAX_KEY_BYTES {
        return Err(TieredPackError::InvalidKey(format!("key length {} exceeds max {MAX_KEY_BYTES}", key.len())));
    }
    if key.as_bytes().contains(&0) {
        return Err(TieredPackError::InvalidKey("key must not contain NUL bytes".to_string()));
    }
    Ok(())
}

fn pack_file_name(key: &str) -> String {
    let key_hash = blake3::hash(key.as_bytes()).to_hex();
    format!("{key_hash}.{PACK_FILE_EXTENSION}")
}

fn max_pack_file_bytes(max_entry_bytes: u64) -> u64 {
    (PACK_HEADER_BYTES as u64).saturating_add(MAX_KEY_BYTES as u64).saturating_add(max_entry_bytes)
}

fn allocate_write_seq(state: &mut PackState) -> u64 {
    state.next_write_seq = state.next_write_seq.saturating_add(1);
    state.next_write_seq
}

fn lookup_indexed<'a>(state: &'a PackState, key: &str) -> Option<(PackTier, &'a IndexEntry)> {
    if let Some(entry) = state.hot.get(key) {
        return Some((PackTier::Hot, entry));
    }
    state.cold.get(key).map(|entry| (PackTier::Cold, entry))
}

fn insert_hot_index(state: &mut PackState, key: String, entry: IndexEntry) {
    state.hot_bytes = state.hot_bytes.saturating_add(entry.size_bytes);
    state.hot_order.insert(entry.write_seq, key.clone());
    state.hot.insert(key, entry);
}

fn insert_cold_index(state: &mut PackState, key: String, entry: IndexEntry) {
    state.cold_bytes = state.cold_bytes.saturating_add(entry.size_bytes);
    state.cold_order.insert(entry.write_seq, key.clone());
    state.cold.insert(key, entry);
}

fn quarantine_indexed_entry(state: &mut PackState, tier: PackTier, key: &str, path: &Path) {
    let _ = fs::remove_file(path);
    match tier {
        PackTier::Hot => {
            if let Some(old) = state.hot.remove(key) {
                state.hot_order.remove(&old.write_seq);
                state.hot_bytes = state.hot_bytes.saturating_sub(old.size_bytes);
            }
        }
        PackTier::Cold => {
            if let Some(old) = state.cold.remove(key) {
                state.cold_order.remove(&old.write_seq);
                state.cold_bytes = state.cold_bytes.saturating_sub(old.size_bytes);
            }
        }
    }
    state.integrity_failures = state.integrity_failures.saturating_add(1);
}

fn enforce_budgets(config: &TieredPackConfig, state: &mut PackState) -> Result<(), TieredPackError> {
    if let Some(cold_dir) = &config.cold_dir {
        while state.hot_bytes > config.hot_budget_bytes {
            let Some((_, oldest_key)) = state.hot_order.pop_first() else {
                break;
            };
            let Some(entry) = state.hot.remove(&oldest_key) else {
                continue;
            };
            state.hot_bytes = state.hot_bytes.saturating_sub(entry.size_bytes);

            let src_path = config.hot_dir.join(&entry.file_name);
            let dst_path = cold_dir.join(&entry.file_name);
            move_file_or_copy(&src_path, &dst_path, cold_dir)?;

            insert_cold_index(state, oldest_key, entry);
            state.demotions = state.demotions.saturating_add(1);
        }

        while state.cold_bytes > config.cold_budget_bytes {
            let Some((_, oldest_key)) = state.cold_order.pop_first() else {
                break;
            };
            let Some(entry) = state.cold.remove(&oldest_key) else {
                continue;
            };
            state.cold_bytes = state.cold_bytes.saturating_sub(entry.size_bytes);
            remove_file_if_present(&cold_dir.join(&entry.file_name))?;
            state.evictions = state.evictions.saturating_add(1);
        }
    } else {
        while state.hot_bytes > config.hot_budget_bytes {
            let Some((_, oldest_key)) = state.hot_order.pop_first() else {
                break;
            };
            let Some(entry) = state.hot.remove(&oldest_key) else {
                continue;
            };
            state.hot_bytes = state.hot_bytes.saturating_sub(entry.size_bytes);
            remove_file_if_present(&config.hot_dir.join(&entry.file_name))?;
            state.evictions = state.evictions.saturating_add(1);
        }
    }

    Ok(())
}

fn scan_tier_dir(
    dir: &Path,
    tier: PackTier,
    max_entry_bytes: u64,
    state: &mut PackState,
) -> Result<(), TieredPackError> {
    let entries = fs::read_dir(dir).map_err(|source| TieredPackError::Io {
        context: format!("scan-tier-dir:{}", dir.display()),
        source,
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| TieredPackError::Io {
            context: format!("read-tier-entry:{}", dir.display()),
            source,
        })?;
        let path = entry.path();
        let is_pack = path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext == PACK_FILE_EXTENSION);
        if is_pack && path.is_file() {
            paths.push(path);
        }
    }
    paths.sort();

    let max_file_bytes = max_pack_file_bytes(max_entry_bytes);
    for path in paths {
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()).map(str::to_string) else {
            continue;
        };
        let raw = match read_bounded_file(&path, max_file_bytes) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(ReadBoundedError::TooLarge) => {
                let _ = fs::remove_file(&path);
                state.integrity_failures = state.integrity_failures.saturating_add(1);
                continue;
            }
            Err(ReadBoundedError::Io(source)) => {
                return Err(TieredPackError::Io {
                    context: format!("read-scan-entry:{}", path.display()),
                    source,
                });
            }
        };

        let decoded = match decode_and_verify_pack_entry(&raw, max_entry_bytes) {
            Ok(record) if pack_file_name(&record.key) == file_name => record,
            _ => {
                let _ = fs::remove_file(&path);
                state.integrity_failures = state.integrity_failures.saturating_add(1);
                continue;
            }
        };

        state.next_write_seq = state.next_write_seq.max(decoded.write_seq);
        let size_bytes = decoded.value.len() as u64;
        let index_entry = IndexEntry {
            file_name,
            entry_digest: decoded.entry_digest,
            write_seq: decoded.write_seq,
            size_bytes,
            mutability: decoded.mutability,
        };

        match tier {
            PackTier::Hot => {
                if let Some(prev) = state.hot.remove(&decoded.key) {
                    state.hot_order.remove(&prev.write_seq);
                    state.hot_bytes = state.hot_bytes.saturating_sub(prev.size_bytes);
                }
                insert_hot_index(state, decoded.key, index_entry);
            }
            PackTier::Cold => {
                // If hot already contains this key (e.g., crash midway through cross-device
                // demotion), keep the newer sequence and drop the stale duplicate.
                if let Some(hot_existing) = state.hot.get(&decoded.key) {
                    if hot_existing.write_seq >= index_entry.write_seq {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if let Some(old_hot) = state.hot.remove(&decoded.key) {
                        state.hot_order.remove(&old_hot.write_seq);
                        state.hot_bytes = state.hot_bytes.saturating_sub(old_hot.size_bytes);
                    }
                }
                insert_cold_index(state, decoded.key, index_entry);
            }
        }
    }

    Ok(())
}

struct DecodedPackRecord {
    key: String,
    mutability: Mutability,
    write_seq: u64,
    entry_digest: [u8; 32],
    value: Vec<u8>,
}

fn encode_pack_entry(
    key: &str,
    value: &[u8],
    mutability: Mutability,
    write_seq: u64,
    entry_digest: [u8; 32],
) -> Result<Vec<u8>, TieredPackError> {
    let key_bytes = key.as_bytes();
    let key_len = u32::try_from(key_bytes.len())
        .map_err(|_| TieredPackError::InvalidKey("key length overflows u32".to_string()))?;
    let value_len = u64::try_from(value.len()).map_err(|_| TieredPackError::EntryTooLarge {
        actual_bytes: u64::MAX,
        max_bytes: u64::MAX,
    })?;

    let mut prefix = [0_u8; PACK_PREFIX_BYTES];
    prefix[0..8].copy_from_slice(&PACK_MAGIC);
    prefix[8] = mutability.encode();
    prefix[9..12].copy_from_slice(&[0, 0, 0]);
    prefix[12..20].copy_from_slice(&write_seq.to_le_bytes());
    prefix[20..52].copy_from_slice(&entry_digest);
    prefix[52..56].copy_from_slice(&key_len.to_le_bytes());
    prefix[56..64].copy_from_slice(&value_len.to_le_bytes());

    let mut header_hasher = blake3::Hasher::new();
    header_hasher.update(&prefix);
    header_hasher.update(key_bytes);
    let header_digest = *header_hasher.finalize().as_bytes();

    let total_len = PACK_HEADER_BYTES
        .checked_add(key_bytes.len())
        .and_then(|len| len.checked_add(value.len()))
        .ok_or_else(|| TieredPackError::InvalidConfig("pack entry length overflow".to_string()))?;

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&prefix);
    out.extend_from_slice(&header_digest);
    out.extend_from_slice(key_bytes);
    out.extend_from_slice(value);
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CorruptReason {
    TruncatedHeader,
    BadMagic,
    BadMutability,
    NonZeroReserved,
    LengthBounds,
    TotalLengthMismatch,
    HeaderDigestMismatch,
    InvalidKey,
    ValueDigestMismatch,
}

fn decode_and_verify_pack_entry(raw: &[u8], max_entry_bytes: u64) -> Result<DecodedPackRecord, CorruptReason> {
    if raw.len() < PACK_HEADER_BYTES {
        return Err(CorruptReason::TruncatedHeader);
    }
    if raw[0..8] != PACK_MAGIC {
        return Err(CorruptReason::BadMagic);
    }
    let mutability = Mutability::decode(raw[8]).ok_or(CorruptReason::BadMutability)?;
    if raw[9..12] != [0, 0, 0] {
        return Err(CorruptReason::NonZeroReserved);
    }

    let write_seq = u64::from_le_bytes(raw[12..20].try_into().map_err(|_| CorruptReason::TruncatedHeader)?);
    let entry_digest: [u8; 32] = raw[20..52].try_into().map_err(|_| CorruptReason::TruncatedHeader)?;
    let key_len = u32::from_le_bytes(raw[52..56].try_into().map_err(|_| CorruptReason::TruncatedHeader)?) as usize;
    let value_len = u64::from_le_bytes(raw[56..64].try_into().map_err(|_| CorruptReason::TruncatedHeader)?);
    let stored_header_digest: [u8; 32] = raw[64..96].try_into().map_err(|_| CorruptReason::TruncatedHeader)?;

    if key_len == 0 || key_len > MAX_KEY_BYTES || value_len > max_entry_bytes {
        return Err(CorruptReason::LengthBounds);
    }
    let value_len_usize = usize::try_from(value_len).map_err(|_| CorruptReason::LengthBounds)?;
    let expected_total = PACK_HEADER_BYTES
        .checked_add(key_len)
        .and_then(|len| len.checked_add(value_len_usize))
        .ok_or(CorruptReason::LengthBounds)?;
    if raw.len() != expected_total {
        return Err(CorruptReason::TotalLengthMismatch);
    }

    let key_end = PACK_HEADER_BYTES + key_len;
    let key_slice = &raw[PACK_HEADER_BYTES..key_end];
    let value_slice = &raw[key_end..];

    let mut header_hasher = blake3::Hasher::new();
    header_hasher.update(&raw[0..PACK_PREFIX_BYTES]);
    header_hasher.update(key_slice);
    let actual_header_digest = *header_hasher.finalize().as_bytes();
    if actual_header_digest != stored_header_digest {
        return Err(CorruptReason::HeaderDigestMismatch);
    }

    let key = std::str::from_utf8(key_slice).map_err(|_| CorruptReason::InvalidKey)?.to_string();
    if validate_key(&key).is_err() {
        return Err(CorruptReason::InvalidKey);
    }

    let actual_value_digest = *blake3::hash(value_slice).as_bytes();
    if actual_value_digest != entry_digest {
        return Err(CorruptReason::ValueDigestMismatch);
    }

    Ok(DecodedPackRecord {
        key,
        mutability,
        write_seq,
        entry_digest,
        value: value_slice.to_vec(),
    })
}

enum ReadBoundedError {
    TooLarge,
    Io(std::io::Error),
}

fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, ReadBoundedError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ReadBoundedError::Io(err)),
    };
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut bytes).map_err(ReadBoundedError::Io)?;
    if bytes.len() as u64 > max_bytes {
        return Err(ReadBoundedError::TooLarge);
    }
    Ok(Some(bytes))
}

fn write_and_sync_temp_file(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile, TieredPackError> {
    let mut temp = Builder::new().prefix(".pack-tmp-").tempfile_in(dir).map_err(|source| TieredPackError::Io {
        context: format!("create-pack-temp:{}", dir.display()),
        source,
    })?;
    temp.write_all(bytes).map_err(|source| TieredPackError::Io {
        context: format!("write-pack-temp:{}", dest.display()),
        source,
    })?;
    temp.as_file().sync_data().map_err(|source| TieredPackError::Io {
        context: format!("sync-pack-temp:{}", dest.display()),
        source,
    })?;
    Ok(temp)
}

fn write_atomic_file(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<(), TieredPackError> {
    let temp = write_and_sync_temp_file(dir, dest, bytes)?;
    temp.persist(dest).map_err(|err| TieredPackError::Io {
        context: format!("persist-pack-file:{}", dest.display()),
        source: err.error,
    })?;
    Ok(())
}

fn move_file_or_copy(src: &Path, dst: &Path, dst_dir: &Path) -> Result<(), TieredPackError> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_rename_unlink(src, dst, dst_dir)
}

fn copy_rename_unlink(src: &Path, dst: &Path, dst_dir: &Path) -> Result<(), TieredPackError> {
    let bytes = fs::read(src).map_err(|source| TieredPackError::Io {
        context: format!("read-demote-source:{}", src.display()),
        source,
    })?;
    write_atomic_file(dst_dir, dst, &bytes)?;
    remove_file_if_present(src)
}

fn remove_file_if_present(path: &Path) -> Result<(), TieredPackError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(TieredPackError::Io {
            context: format!("remove-pack-file:{}", path.display()),
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn pack_codec_detects_any_single_bit_flip() {
        let key = "o/sample-artifact-01";
        let value = b"compiled-object-bytes-0123456789";
        let digest = *blake3::hash(value).as_bytes();
        let encoded = encode_pack_entry(key, value, Mutability::Immutable, 7, digest).expect("encode");

        let decoded = decode_and_verify_pack_entry(&encoded, 1024).expect("valid decode");
        assert_eq!(decoded.key, key);
        assert_eq!(decoded.value, value);
        assert_eq!(decoded.write_seq, 7);
        assert_eq!(decoded.mutability, Mutability::Immutable);
        assert_eq!(decoded.entry_digest, digest);

        for byte_index in 0..encoded.len() {
            let mut corrupted = encoded.clone();
            corrupted[byte_index] ^= 0x01;
            assert!(
                decode_and_verify_pack_entry(&corrupted, 1024).is_err(),
                "bit flip at byte {byte_index} must fail verification"
            );
        }
    }

    #[test]
    fn copy_rename_unlink_moves_atomically_and_removes_source() {
        let dir = tempdir().expect("tempdir");
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        fs::create_dir_all(&src_dir).expect("create src");
        fs::create_dir_all(&dst_dir).expect("create dst");

        let src = src_dir.join("entry.pack");
        let dst = dst_dir.join("entry.pack");
        fs::write(&src, b"payload-bytes").expect("write src");

        copy_rename_unlink(&src, &dst, &dst_dir).expect("copy_rename_unlink");
        assert!(!src.exists(), "source file should be unlinked");
        assert_eq!(fs::read(&dst).expect("read dst"), b"payload-bytes");
    }

    #[test]
    fn store_reopen_recovers_valid_entries_and_quarantines_corrupt_files() {
        let dir = tempdir().expect("tempdir");
        let hot_dir = dir.path().join("hot");
        let cold_dir = dir.path().join("cold");
        let config = TieredPackConfig {
            hot_dir: hot_dir.clone(),
            hot_budget_bytes: 128,
            cold_dir: Some(cold_dir.clone()),
            cold_budget_bytes: 256,
            max_entry_bytes: 1024,
        };

        {
            let store = TieredPackStore::open(config.clone()).expect("open");
            store.put("o/one", &[1_u8; 64], Mutability::Immutable).expect("put one");
            store.put("o/two", &[2_u8; 64], Mutability::Immutable).expect("put two");
            store.put("o/three", &[3_u8; 64], Mutability::Immutable).expect("put three");
            // Corrupt a stray .pack file in hot_dir.
            fs::write(hot_dir.join("corrupt.pack"), b"not-a-valid-pack").expect("write corrupt");
        }

        let reopened = TieredPackStore::open(config).expect("reopen");
        let stats = reopened.stats();
        assert_eq!(stats.integrity_failures, 1);
        assert_eq!(stats.hot_entries, 2);
        assert_eq!(stats.cold_entries, 1);
        assert_eq!(reopened.get("o/one").expect("get one"), Some(vec![1_u8; 64]));
        assert_eq!(reopened.get("o/two").expect("get two"), Some(vec![2_u8; 64]));
        assert_eq!(reopened.get("o/three").expect("get three"), Some(vec![3_u8; 64]));
        assert!(!hot_dir.join("corrupt.pack").exists());
    }

    #[test]
    fn config_and_bounds_validation_rejects_invalid_inputs() {
        let dir = tempdir().expect("tempdir");
        let same = dir.path().join("same");
        let dup_cfg = TieredPackConfig {
            hot_dir: same.clone(),
            hot_budget_bytes: 64,
            cold_dir: Some(same),
            cold_budget_bytes: 64,
            max_entry_bytes: 64,
        };
        assert!(matches!(TieredPackStore::open(dup_cfg), Err(TieredPackError::InvalidConfig(_))));

        let store = Arc::new(
            TieredPackStore::open(TieredPackConfig {
                hot_dir: dir.path().join("hot"),
                hot_budget_bytes: 128,
                cold_dir: None,
                cold_budget_bytes: 0,
                max_entry_bytes: 16,
            })
            .expect("open"),
        );

        assert!(matches!(store.put("", b"x", Mutability::Immutable), Err(TieredPackError::InvalidKey(_))));
        assert!(matches!(store.put("bad\0key", b"x", Mutability::Immutable), Err(TieredPackError::InvalidKey(_))));
        assert!(matches!(
            store.put("o/big", &[0_u8; 17], Mutability::Immutable),
            Err(TieredPackError::EntryTooLarge {
                actual_bytes: 17,
                max_bytes: 16
            })
        ));

        let bad_queue_cfg = AsyncPutQueueConfig {
            max_queued_entries: 4,
            max_queued_bytes: 64,
            worker_threads: 0,
            backpressure: PutBackpressurePolicy::RejectQueueFull,
        };
        assert!(matches!(
            AsyncPutQueue::new(Arc::clone(&store), bad_queue_cfg),
            Err(AsyncPutError::InvalidConfig(_))
        ));
    }

    #[test]
    fn remote_mirror_errors_and_panics_do_not_fail_local_persistence() {
        let dir = tempdir().expect("tempdir");
        let store = Arc::new(
            TieredPackStore::open(TieredPackConfig {
                hot_dir: dir.path().join("hot"),
                hot_budget_bytes: 4096,
                cold_dir: None,
                cold_budget_bytes: 0,
                max_entry_bytes: 1024,
            })
            .expect("open"),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);
        let hook: RemoteMirrorHook = Arc::new(move |key, _bytes| {
            let n = calls_hook.fetch_add(1, Ordering::SeqCst);
            if key == "o/panic" {
                panic!("simulated mirror panic");
            }
            if n % 2 == 0 {
                Err("transient remote outage".to_string())
            } else {
                Ok(())
            }
        });

        let queue = AsyncPutQueue::with_remote_mirror(
            Arc::clone(&store),
            AsyncPutQueueConfig {
                max_queued_entries: 16,
                max_queued_bytes: 8192,
                worker_threads: 1,
                backpressure: PutBackpressurePolicy::RejectQueueFull,
            },
            hook,
        )
        .expect("create queue");

        queue.enqueue_put("o/err", b"first".to_vec(), Mutability::Immutable).expect("enqueue err");
        queue.enqueue_put("o/ok", b"second".to_vec(), Mutability::Immutable).expect("enqueue ok");
        queue.enqueue_put("o/panic", b"third".to_vec(), Mutability::Immutable).expect("enqueue panic");
        queue.flush();

        let stats = queue.stats();
        assert_eq!(stats.total_persisted, 3);
        assert_eq!(stats.persist_errors, 0);
        assert_eq!(stats.remote_mirror_ok, 1);
        assert_eq!(stats.remote_mirror_errors, 2);
        assert_eq!(store.get("o/err").expect("get err"), Some(b"first".to_vec()));
        assert_eq!(store.get("o/ok").expect("get ok"), Some(b"second".to_vec()));
        assert_eq!(store.get("o/panic").expect("get panic"), Some(b"third".to_vec()));

        queue.shutdown();
        assert!(matches!(
            queue.enqueue_put("o/after", b"nope".to_vec(), Mutability::Immutable),
            Err(AsyncPutError::Shutdown)
        ));
    }

    #[test]
    fn concurrent_16_readers_and_writers_actor_stress_no_deadlock() {
        let dir = tempdir().expect("tempdir");
        let store = Arc::new(
            TieredPackStore::open(TieredPackConfig {
                hot_dir: dir.path().join("hot"),
                hot_budget_bytes: 256 * 1024,
                cold_dir: Some(dir.path().join("cold")),
                cold_budget_bytes: 256 * 1024,
                max_entry_bytes: 4096,
            })
            .expect("open tiered store"),
        );

        // Pre-seed 16 immutable entries for concurrent lock-free reads.
        for idx in 0..16_usize {
            let key = format!("o/seed-{idx}");
            let val = format!("seed-value-{idx}-payload").into_bytes();
            let outcome = store.put(&key, &val, Mutability::Immutable).expect("seed put");
            assert!(matches!(outcome, PutOutcome::Inserted { .. }));
        }

        let mirrored = Arc::new(AtomicUsize::new(0));
        let mirrored_hook = Arc::clone(&mirrored);
        let queue = Arc::new(
            AsyncPutQueue::with_remote_mirror(
                Arc::clone(&store),
                AsyncPutQueueConfig {
                    max_queued_entries: 64,
                    max_queued_bytes: 128 * 1024,
                    worker_threads: 4,
                    backpressure: PutBackpressurePolicy::SyncFallback,
                },
                Arc::new(move |_, _| {
                    mirrored_hook.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }),
            )
            .expect("create async put queue"),
        );

        let mut handles = Vec::new();
        // 8 concurrent writer threads (16 total concurrent reader/writer threads)
        for writer_id in 0..8_usize {
            let q = Arc::clone(&queue);
            handles.push(thread::spawn(move || {
                for item in 0..20_usize {
                    let key = format!("o/w{writer_id}/k{item}");
                    let val = format!("writer-{writer_id}-item-{item}-bytes").into_bytes();
                    q.enqueue_put(key.clone(), val.clone(), Mutability::Immutable).expect("enqueue");
                    // Immediate read-your-writes coherence while other writers & readers run.
                    assert_eq!(q.get(&key).expect("coherent get"), Some(val));
                }
                // Also exercise manifest updates concurrently.
                for rev in 0..5_usize {
                    let key = format!("m/manifest-{writer_id}");
                    let val = format!("manifest-{writer_id}-rev-{rev}").into_bytes();
                    q.enqueue_put(key.clone(), val.clone(), Mutability::Manifest).expect("enqueue manifest");
                    assert!(q.get(&key).expect("manifest get").is_some());
                }
            }));
        }

        // 8 concurrent reader threads hammering seed reads + stats() lock-free
        for reader_id in 0..8_usize {
            let q = Arc::clone(&queue);
            let s = Arc::clone(&store);
            handles.push(thread::spawn(move || {
                for round in 0..40_usize {
                    let idx = (reader_id + round) % 16;
                    let key = format!("o/seed-{idx}");
                    let expected = format!("seed-value-{idx}-payload").into_bytes();
                    assert_eq!(q.get(&key).expect("queue seed get"), Some(expected.clone()));
                    assert_eq!(s.get(&key).expect("store seed get"), Some(expected));
                    let _ = q.stats();
                    let _ = s.stats();
                }
            }));
        }

        for handle in handles {
            handle.join().expect("thread join without panic or deadlock");
        }

        queue.flush();
        for writer_id in 0..8_usize {
            for item in 0..20_usize {
                let key = format!("o/w{writer_id}/k{item}");
                let expected = format!("writer-{writer_id}-item-{item}-bytes").into_bytes();
                assert_eq!(store.get(&key).expect("persisted get"), Some(expected));
            }
            let mkey = format!("m/manifest-{writer_id}");
            let expected_final = format!("manifest-{writer_id}-rev-4").into_bytes();
            assert_eq!(store.get(&mkey).expect("final manifest"), Some(expected_final));
        }

        let q_stats = queue.stats();
        assert_eq!(q_stats.queued_entries, 0);
        assert_eq!(q_stats.queued_bytes, 0);
        assert_eq!(q_stats.persist_errors, 0);
        assert_eq!(q_stats.total_persisted, 8 * 25);
        assert_eq!(mirrored.load(Ordering::Relaxed), 8 * 25);

        queue.shutdown();
    }
}
