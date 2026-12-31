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
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::thread;
use std::thread::JoinHandle;

use tempfile::Builder;
use thiserror::Error;

/// Maximum allowed UTF-8 key length in bytes.
pub const MAX_KEY_BYTES: usize = 4096;

/// Maximum number of background worker threads permitted per queue.
pub const MAX_WORKER_THREADS: usize = 64;

const PACK_MAGIC: [u8; 8] = *b"MNTLPK01";
const PACK_PREFIX_BYTES: usize = 64;
const PACK_HEADER_BYTES: usize = 96;
const PACK_FILE_EXTENSION: &str = "pack";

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

/// Write-once, integrity-verified, two-tier local pack store.
#[derive(Debug)]
pub struct TieredPackStore {
    config: TieredPackConfig,
    state: Mutex<PackState>,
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

        Ok(Self {
            config,
            state: Mutex::new(state),
        })
    }

    /// Return the store configuration.
    pub fn config(&self) -> &TieredPackConfig {
        &self.config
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

        loop {
            let (write_seq, target_tier) = {
                let mut state = lock_unpoisoned(&self.state);
                if let Some((_, existing)) = lookup_indexed(&state, key) {
                    if existing.entry_digest == entry_digest {
                        return Ok(PutOutcome::IdempotentNoOp {
                            entry_digest,
                            write_seq: existing.write_seq,
                        });
                    }
                    if existing.mutability == Mutability::Immutable || mutability == Mutability::Immutable {
                        return Ok(PutOutcome::AlreadyPresentImmutable {
                            existing_digest: existing.entry_digest,
                            attempted_digest: entry_digest,
                        });
                    }
                }
                let Some(tier) = target_tier else {
                    return Ok(PutOutcome::SkippedExceedsBudget);
                };
                (allocate_write_seq(&mut state), tier)
            };

            let target_dir = match target_tier {
                PackTier::Hot => &self.config.hot_dir,
                PackTier::Cold => {
                    self.config.cold_dir.as_ref().expect("cold_dir must be Some when target_tier is PackTier::Cold")
                }
            };
            let dest_path = target_dir.join(&file_name);

            // Encode, write temp file, and sync_data() OUTSIDE self.state mutex so
            // concurrent reads and writes do not serialize on disk I/O.
            let encoded = encode_pack_entry(key, value, mutability, write_seq, entry_digest)?;
            let temp = write_and_sync_temp_file(target_dir, &dest_path, &encoded)?;

            let mut state = lock_unpoisoned(&self.state);
            let existing_tier = if let Some((tier, existing)) = lookup_indexed(&state, key) {
                if existing.entry_digest == entry_digest {
                    return Ok(PutOutcome::IdempotentNoOp {
                        entry_digest,
                        write_seq: existing.write_seq,
                    });
                }
                if existing.mutability == Mutability::Immutable || mutability == Mutability::Immutable {
                    return Ok(PutOutcome::AlreadyPresentImmutable {
                        existing_digest: existing.entry_digest,
                        attempted_digest: entry_digest,
                    });
                }
                if existing.write_seq > write_seq {
                    // A newer manifest commit raced ahead while we wrote our temp file.
                    // Drop lock + temp file and retry with a fresh monotonic write_seq.
                    drop(state);
                    drop(temp);
                    continue;
                }
                Some(tier)
            } else {
                None
            };

            temp.persist(&dest_path).map_err(|err| TieredPackError::Io {
                context: format!("persist-pack-file:{}", dest_path.display()),
                source: err.error,
            })?;

            if let Some(old_tier) = existing_tier {
                match old_tier {
                    PackTier::Hot => {
                        if let Some(old) = state.hot.remove(key) {
                            state.hot_order.remove(&old.write_seq);
                            state.hot_bytes = state.hot_bytes.saturating_sub(old.size_bytes);
                            if target_tier != PackTier::Hot {
                                remove_file_if_present(&self.config.hot_dir.join(&old.file_name))?;
                            }
                        }
                    }
                    PackTier::Cold => {
                        if let Some(old) = state.cold.remove(key) {
                            state.cold_order.remove(&old.write_seq);
                            state.cold_bytes = state.cold_bytes.saturating_sub(old.size_bytes);
                            if target_tier != PackTier::Cold
                                && let Some(cold_dir) = &self.config.cold_dir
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
                PackTier::Hot => insert_hot_index(&mut state, key.to_string(), entry),
                PackTier::Cold => insert_cold_index(&mut state, key.to_string(), entry),
            }
            enforce_budgets(&self.config, &mut state)?;
            return if existing_tier.is_some() {
                Ok(PutOutcome::UpdatedManifest {
                    entry_digest,
                    write_seq,
                })
            } else {
                Ok(PutOutcome::Inserted {
                    entry_digest,
                    write_seq,
                })
            };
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
                let state = lock_unpoisoned(&self.state);
                lookup_indexed(&state, key).and_then(|(tier, entry)| {
                    let path = match tier {
                        PackTier::Hot => self.config.hot_dir.join(&entry.file_name),
                        PackTier::Cold => self.config.cold_dir.as_ref()?.join(&entry.file_name),
                    };
                    Some((tier, entry.entry_digest, entry.write_seq, path))
                })
            }) else {
                return Ok(None);
            };

            // Perform file read and BLAKE3 verification OUTSIDE self.state mutex.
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

            // Re-acquire lock to distinguish genuine corruption from a concurrent tier
            // demotion, manifest update, or eviction.
            let mut state = lock_unpoisoned(&self.state);
            match lookup_indexed(&state, key) {
                Some((cur_tier, cur_entry))
                    if cur_tier == tier
                        && cur_entry.write_seq == expected_write_seq
                        && cur_entry.entry_digest == expected_digest =>
                {
                    quarantine_indexed_entry(&mut state, tier, key, &path);
                    return Ok(None);
                }
                Some(_) => continue,
                None => return Ok(None),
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
        let state = lock_unpoisoned(&self.state);
        lookup_indexed(&state, key).map(|(tier, entry)| EntryMetadata {
            tier,
            entry_digest: entry.entry_digest,
            write_seq: entry.write_seq,
            size_bytes: entry.size_bytes,
            mutability: entry.mutability,
        })
    }

    /// Return the current on-disk path for `key` if indexed in hot or cold tier.
    pub fn entry_path(&self, key: &str) -> Option<PathBuf> {
        let state = lock_unpoisoned(&self.state);
        let (tier, entry) = lookup_indexed(&state, key)?;
        match tier {
            PackTier::Hot => Some(self.config.hot_dir.join(&entry.file_name)),
            PackTier::Cold => self.config.cold_dir.as_ref().map(|dir| dir.join(&entry.file_name)),
        }
    }

    /// Snapshot current store occupancy and lifecycle counters.
    pub fn stats(&self) -> TieredPackStats {
        let state = lock_unpoisoned(&self.state);
        TieredPackStats {
            hot_entries: state.hot.len(),
            hot_bytes: state.hot_bytes,
            cold_entries: state.cold.len(),
            cold_bytes: state.cold_bytes,
            demotions: state.demotions,
            evictions: state.evictions,
            integrity_failures: state.integrity_failures,
        }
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
    shutting_down: bool,
    stats: AsyncPutQueueStats,
}

struct QueueShared {
    store: Arc<TieredPackStore>,
    config: AsyncPutQueueConfig,
    remote_mirror: Option<RemoteMirrorHook>,
    state: Mutex<QueueState>,
    work_available: Condvar,
    drained: Condvar,
}

/// Non-blocking asynchronous PUT queue with read-your-writes coherence backed
/// by a [`TieredPackStore`] and an optional asynchronous [`RemoteMirrorHook`].
pub struct AsyncPutQueue {
    shared: Arc<QueueShared>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for AsyncPutQueue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AsyncPutQueue")
            .field("config", &self.shared.config)
            .field("has_remote_mirror", &self.shared.remote_mirror.is_some())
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
        let shared = Arc::new(QueueShared {
            store,
            config: config.clone(),
            remote_mirror,
            state: Mutex::new(QueueState::default()),
            work_available: Condvar::new(),
            drained: Condvar::new(),
        });

        let mut handles = Vec::with_capacity(config.worker_threads);
        for index in 0..config.worker_threads {
            let worker_shared = Arc::clone(&shared);
            let builder = thread::Builder::new().name(format!("crunch-async-put-{index}"));
            match builder.spawn(move || worker_loop(worker_shared)) {
                Ok(handle) => handles.push(handle),
                Err(source) => {
                    {
                        let mut state = lock_unpoisoned(&shared.state);
                        state.shutting_down = true;
                        shared.work_available.notify_all();
                    }
                    for handle in handles {
                        let _ = handle.join();
                    }
                    return Err(AsyncPutError::WorkerSpawn(source));
                }
            }
        }

        Ok(Self {
            shared,
            workers: Mutex::new(handles),
        })
    }

    /// Return the underlying [`TieredPackStore`].
    pub fn store(&self) -> &Arc<TieredPackStore> {
        &self.shared.store
    }

    /// Return the queue configuration.
    pub fn config(&self) -> &AsyncPutQueueConfig {
        &self.shared.config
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
        let max_entry_bytes = self.shared.store.config().max_entry_bytes;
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

        let entry_digest = *blake3::hash(&value).as_bytes();
        let value: Arc<[u8]> = Arc::from(value);
        let mut state = lock_unpoisoned(&self.shared.state);
        if state.shutting_down {
            return Err(AsyncPutError::Shutdown);
        }

        if let Some(outcome) = check_existing_coherence(&state, &self.shared.store, &key, entry_digest, mutability) {
            return Ok(outcome);
        }

        let would_exceed_entries = state.stats.queued_entries.saturating_add(1) > self.shared.config.max_queued_entries;
        let would_exceed_bytes =
            state.stats.queued_bytes.saturating_add(value_len) > self.shared.config.max_queued_bytes;

        if would_exceed_entries || would_exceed_bytes {
            match self.shared.config.backpressure {
                PutBackpressurePolicy::RejectQueueFull => {
                    state.stats.rejected_full = state.stats.rejected_full.saturating_add(1);
                    return Err(AsyncPutError::QueueFull {
                        queued_entries: state.stats.queued_entries,
                        queued_bytes: state.stats.queued_bytes,
                    });
                }
                PutBackpressurePolicy::SyncFallback => {
                    // Wait until no older queued or in-flight write for the same key is active
                    // so manifest write ordering cannot invert.
                    while state.pending.contains_key(&key) || state.in_flight_keys.contains(&key) {
                        state = wait_unpoisoned(&self.shared.drained, state);
                        if state.shutting_down {
                            return Err(AsyncPutError::Shutdown);
                        }
                    }
                    // Re-check coherence after waiting: an earlier write for `key` may now be
                    // persisted with the same digest or as an immutable entry.
                    if let Some(outcome) =
                        check_existing_coherence(&state, &self.shared.store, &key, entry_digest, mutability)
                    {
                        return Ok(outcome);
                    }

                    // Track this SyncFallback in `in_flight_keys`, `in_flight_seqs`, and
                    // `pending` BEFORE dropping the mutex so concurrent Manifest writes cannot
                    // invert order and `flush()` strictly waits for completion.
                    state.next_seq = state.next_seq.saturating_add(1);
                    let seq = state.next_seq;
                    state.in_flight_keys.insert(key.clone());
                    state.in_flight_seqs.insert(seq);
                    state.pending.insert(key.clone(), PendingEntry {
                        seq,
                        value: Arc::clone(&value),
                        entry_digest,
                        mutability,
                    });
                    let mut in_flight = InFlightGuard::new(&self.shared, key.clone(), seq, true, None);
                    drop(state);

                    let put_result = self.shared.store.put(&key, &value, mutability);
                    let outcome = {
                        let mut state = lock_unpoisoned(&self.shared.state);
                        in_flight.clear_pending_and_queued(&mut state);
                        state.stats.sync_fallbacks = state.stats.sync_fallbacks.saturating_add(1);
                        match put_result {
                            Ok(outcome) => {
                                let should_mirror =
                                    matches!(outcome, PutOutcome::Inserted { .. } | PutOutcome::UpdatedManifest { .. });
                                if should_mirror {
                                    state.stats.total_persisted = state.stats.total_persisted.saturating_add(1);
                                }
                                if !should_mirror || self.shared.remote_mirror.is_none() {
                                    in_flight.finish(&mut state);
                                    return Ok(EnqueueOutcome::PersistedSync(outcome));
                                }
                                outcome
                            }
                            Err(err) => {
                                state.stats.persist_errors = state.stats.persist_errors.saturating_add(1);
                                in_flight.finish(&mut state);
                                return Err(AsyncPutError::Store(err));
                            }
                        }
                    };

                    // Invoke RemoteMirrorHook outside QueueShared::state mutex while keeping
                    // `in_flight_keys` and `in_flight_seqs` armed until mirror finishes.
                    let mirror_succeeded = if let Some(hook) = &self.shared.remote_mirror {
                        matches!(catch_unwind(AssertUnwindSafe(|| hook(&key, &value))), Ok(Ok(())))
                    } else {
                        false
                    };
                    let mut state = lock_unpoisoned(&self.shared.state);
                    if mirror_succeeded {
                        state.stats.remote_mirror_ok = state.stats.remote_mirror_ok.saturating_add(1);
                    } else {
                        state.stats.remote_mirror_errors = state.stats.remote_mirror_errors.saturating_add(1);
                    }
                    in_flight.finish(&mut state);
                    return Ok(EnqueueOutcome::PersistedSync(outcome));
                }
            }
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
        state.stats.queued_entries = state.stats.queued_entries.saturating_add(1);
        state.stats.queued_bytes = state.stats.queued_bytes.saturating_add(value_len);
        state.stats.total_enqueued = state.stats.total_enqueued.saturating_add(1);
        self.shared.work_available.notify_one();

        Ok(EnqueueOutcome::Queued { entry_digest })
    }

    /// Read a value with read-your-writes coherence: checks the in-memory
    /// pending table first (verifying BLAKE3 digest outside the mutex) before
    /// falling through to [`TieredPackStore::get`].
    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>, AsyncPutError> {
        validate_key(key).map_err(|err| AsyncPutError::InvalidKey(err.to_string()))?;
        let pending_hit = {
            let state = lock_unpoisoned(&self.shared.state);
            state.pending.get(key).map(|entry| (Arc::clone(&entry.value), entry.entry_digest))
        };
        if let Some((value, expected_digest)) = pending_hit {
            let actual_digest = *blake3::hash(&value).as_bytes();
            if actual_digest == expected_digest {
                let bytes = value.to_vec();
                {
                    let mut state = lock_unpoisoned(&self.shared.state);
                    state.stats.pending_read_hits = state.stats.pending_read_hits.saturating_add(1);
                }
                return Ok(Some(bytes));
            }
        }
        self.shared.store.get(key).map_err(AsyncPutError::Store)
    }

    /// Block until all entries enqueued prior to this call finish persisting
    /// (including their asynchronous remote mirror hooks).
    pub fn flush(&self) {
        let mut state = lock_unpoisoned(&self.shared.state);
        let barrier_seq = state.next_seq;
        while has_work_up_to(&state, barrier_seq) {
            state = wait_unpoisoned(&self.shared.drained, state);
        }
    }

    /// Drain all queued writes cleanly and join every background worker thread.
    ///
    /// Safe to invoke more than once.
    pub fn shutdown(&self) {
        {
            let mut state = lock_unpoisoned(&self.shared.state);
            state.shutting_down = true;
            self.shared.work_available.notify_all();
            self.shared.drained.notify_all();
        }
        let handles = {
            let mut guard = lock_unpoisoned(&self.workers);
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }

    /// Snapshot current queue depth and operational counters.
    pub fn stats(&self) -> AsyncPutQueueStats {
        let state = lock_unpoisoned(&self.shared.state);
        state.stats
    }
}

impl Drop for AsyncPutQueue {
    fn drop(&mut self) {
        self.shutdown();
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

struct InFlightGuard<'a> {
    shared: &'a QueueShared,
    key: String,
    seq: u64,
    pending_active: bool,
    queued_size_bytes: Option<u64>,
    active: bool,
}

impl<'a> InFlightGuard<'a> {
    fn new(
        shared: &'a QueueShared,
        key: String,
        seq: u64,
        pending_active: bool,
        queued_size_bytes: Option<u64>,
    ) -> Self {
        Self {
            shared,
            key,
            seq,
            pending_active,
            queued_size_bytes,
            active: true,
        }
    }

    fn clear_pending_and_queued(&mut self, state: &mut QueueState) {
        if self.pending_active {
            if state.pending.get(&self.key).is_some_and(|entry| entry.seq == self.seq) {
                state.pending.remove(&self.key);
            }
            self.pending_active = false;
        }
        if let Some(size_bytes) = self.queued_size_bytes.take() {
            state.stats.queued_entries = state.stats.queued_entries.saturating_sub(1);
            state.stats.queued_bytes = state.stats.queued_bytes.saturating_sub(size_bytes);
        }
    }

    fn finish(&mut self, state: &mut QueueState) {
        self.clear_pending_and_queued(state);
        state.in_flight_keys.remove(&self.key);
        state.in_flight_seqs.remove(&self.seq);
        self.active = false;
        self.shared.work_available.notify_all();
        self.shared.drained.notify_all();
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = lock_unpoisoned(&self.shared.state);
            self.clear_pending_and_queued(&mut state);
            state.in_flight_keys.remove(&self.key);
            state.in_flight_seqs.remove(&self.seq);
            self.active = false;
            self.shared.work_available.notify_all();
            self.shared.drained.notify_all();
        }
    }
}

fn worker_loop(shared: Arc<QueueShared>) {
    loop {
        let job = {
            let mut state = lock_unpoisoned(&shared.state);
            loop {
                if let Some(job) = pop_next_runnable_job(&mut state) {
                    break job;
                }
                if state.shutting_down && state.queue.is_empty() {
                    return;
                }
                state = wait_unpoisoned(&shared.work_available, state);
            }
        };

        let mut in_flight = InFlightGuard::new(&shared, job.key.clone(), job.seq, true, Some(job.size_bytes));
        let put_result = shared.store.put(&job.key, &job.value, job.mutability);

        // Release queued_entries / queued_bytes and remove `pending` immediately after
        // local TieredPackStore::put finishes — BEFORE slow RemoteMirrorHook I/O!
        let should_mirror = {
            let mut state = lock_unpoisoned(&shared.state);
            in_flight.clear_pending_and_queued(&mut state);
            let should_mirror = match put_result {
                Ok(PutOutcome::Inserted { .. } | PutOutcome::UpdatedManifest { .. }) => {
                    state.stats.total_persisted = state.stats.total_persisted.saturating_add(1);
                    shared.remote_mirror.is_some()
                }
                Ok(
                    PutOutcome::IdempotentNoOp { .. }
                    | PutOutcome::AlreadyPresentImmutable { .. }
                    | PutOutcome::SkippedExceedsBudget,
                ) => false,
                Err(_) => {
                    state.stats.persist_errors = state.stats.persist_errors.saturating_add(1);
                    false
                }
            };
            if !should_mirror {
                in_flight.finish(&mut state);
            }
            should_mirror
        };

        if should_mirror {
            let mirror_succeeded = if let Some(hook) = &shared.remote_mirror {
                matches!(catch_unwind(AssertUnwindSafe(|| hook(&job.key, &job.value))), Ok(Ok(())))
            } else {
                false
            };
            let mut state = lock_unpoisoned(&shared.state);
            if mirror_succeeded {
                state.stats.remote_mirror_ok = state.stats.remote_mirror_ok.saturating_add(1);
            } else {
                state.stats.remote_mirror_errors = state.stats.remote_mirror_errors.saturating_add(1);
            }
            in_flight.finish(&mut state);
        }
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

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn wait_unpoisoned<'a, T>(condvar: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    match condvar.wait(guard) {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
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
}
