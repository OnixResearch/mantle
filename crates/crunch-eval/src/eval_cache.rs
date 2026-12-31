//! Content-addressed incremental Nickel evaluation cache.
//!
//! [`IncrementalEvalCache`] caches Nickel JSON exports in two tiers:
//! 1. A bounded in-memory tier for zero-filesystem-overhead repeated evaluations within a session
//!    or daemon.
//! 2. An optional persistent on-disk tier using atomic temp-file + rename writes and BLAKE3 payload
//!    integrity verification.
//!
//! Every lookup hashes the full transitive import closure discovered by
//! [`crate::watch_imports::source_dependencies`] together with evaluator,
//! stdlib, path, and target metadata. Any single-byte edit, deletion,
//! unreadable transitive import, or corrupt on-disk cache file fails closed
//! into a cache miss and fresh evaluation.

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::UNIX_EPOCH;

use nickel_lang_core::cache::normalize_path;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::EVALUATOR_ID;
use crate::EVALUATOR_VERSION;
use crate::Error;
use crate::Expr;
use crate::backend::EvalBackend;
use crate::backend::EvalRequest;
use crate::backend::default_backend;
use crate::evaluate;
use crate::import_paths_for_file;
use crate::stdlib;
use crate::watch_imports;
use crate::watch_imports::SharedImportCache;
use crate::watch_imports::SharedImportCacheStats;

/// Domain separator and on-disk schema version for [`IncrementalEvalCache`].
pub const EVAL_CACHE_SCHEMA_VERSION: &str = "mantle-eval-cache-v1";

/// On-disk schema version for persistent dependency-graph index snapshots.
pub const DEP_GRAPH_INDEX_SCHEMA_VERSION: &str = "mantle-eval-depgraph-v1";

/// Embedded `nickel-lang-core` version folded into every cache key.
pub const EMBEDDED_NICKEL_VERSION: &str = "0.18.0";

/// Default maximum number of entries retained in the in-memory tier.
pub const DEFAULT_MAX_MEMORY_ENTRIES: u32 = 256;

/// Default maximum number of cache files retained in the on-disk tier.
pub const DEFAULT_MAX_DISK_ENTRIES: usize = 2_048;

/// Default maximum cumulative bytes retained in the on-disk tier (256 MiB).
pub const DEFAULT_MAX_DISK_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum parallel worker threads used by [`IncrementalEvalCache::eval_batch_parallel`].
pub const MAX_PARALLEL_BATCH_WORKERS: usize = 16;

/// Maximum bytes read from any single tracked source file while computing a key (16 MiB).
pub const MAX_CACHE_FILE_BYTES: u64 = 16_777_216;

/// Maximum cumulative bytes read across all tracked source files for one key (128 MiB).
pub const MAX_CACHE_TOTAL_SOURCE_BYTES: u64 = 134_217_728;

/// Maximum bytes accepted from a single on-disk cache entry file (32 MiB).
pub const MAX_CACHE_ENTRY_BYTES: u64 = 33_554_432;

const MAX_DEP_GRAPH_INDEX_BYTES: u64 = 4_194_304;
const MAX_DEP_GRAPH_TRACKED_FILES: usize = 2_048;
const DEP_GRAPH_PREFIX: &str = "depgraph-";
const DEP_GRAPH_SUFFIX: &str = ".json";
const MAX_JSON_EXPORT_DEPTH: usize = 128;
const MAX_JSON_EXPORT_NODES: usize = 65_536;
static TEMP_FILE_NONCE: AtomicU64 = AtomicU64::new(0);

/// Cache outcome returned alongside an evaluated JSON payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvalCacheStatus {
    /// Served directly from the in-memory tier without reading disk or running Nickel.
    HitMemory,
    /// Loaded and BLAKE3-verified from the persistent on-disk cache tier.
    HitDisk,
    /// Cache miss (or fail-closed invalidation/corruption); freshly evaluated by Nickel.
    Miss,
}

/// Evaluation target mode included in the canonical cache key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[derive(Serialize)]
#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvalTarget {
    /// Full JSON export of the entry `.ncl` file.
    FullJson,
    /// Evaluate and export only the selected top-level record fields as a JSON object.
    SelectedRoots { roots: Vec<String> },
    /// Evaluate and export a single dot-separated attribute path lazily.
    AttrPath { segments: Vec<String> },
}

impl EvalTarget {
    /// Construct a full-file JSON export target.
    pub fn full_json() -> Self {
        Self::FullJson
    }

    /// Construct a canonicalized selected-roots target (sorted and deduplicated).
    pub fn selected_roots<I, S>(roots: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut normalized: Vec<String> = roots.into_iter().map(Into::into).collect();
        normalized.sort();
        normalized.dedup();
        Self::SelectedRoots { roots: normalized }
    }

    /// Construct a single attribute-path projection target.
    pub fn attr_path<I, S>(segments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::AttrPath {
            segments: segments.into_iter().map(Into::into).collect(),
        }
    }

    fn canonical_selected_roots(&self) -> Option<Vec<String>> {
        match self {
            Self::FullJson | Self::AttrPath { .. } => None,
            Self::SelectedRoots { roots } => {
                let mut normalized = roots.clone();
                normalized.sort();
                normalized.dedup();
                Some(normalized)
            }
        }
    }
}

/// Result of a cached Nickel evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedEvalResult {
    /// Evaluated JSON output string.
    pub json: String,
    /// Cache tier that satisfied the request.
    pub status: EvalCacheStatus,
    /// Canonical 64-character hex BLAKE3 cache key covering all inputs.
    pub cache_key: String,
    /// Sorted list of all transitively tracked files hashed into `cache_key`.
    pub tracked_files: Vec<PathBuf>,
}

/// Counters tracking cache hit, miss, and fail-closed corruption events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvalCacheStats {
    /// Requests served from the in-memory tier.
    pub memory_hits: u64,
    /// Requests served from the persistent on-disk tier.
    pub disk_hits: u64,
    /// Requests that triggered a fresh Nickel evaluation.
    pub misses: u64,
    /// Corrupt, truncated, mismatched, or invalid on-disk cache entries rejected.
    pub corrupt_disk_entries: u64,
    /// Persistent disk write attempts that failed and were bypassed cleanly.
    pub disk_write_errors: u64,
}

/// A single entry file + projection target submitted to
/// [`IncrementalEvalCache::eval_batch_parallel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchEvalTarget {
    /// Entry `.ncl` file path.
    pub entry: PathBuf,
    /// Projection mode (full JSON, selected roots, or dotted attr path).
    pub target: EvalTarget,
}

impl BatchEvalTarget {
    /// Create a full-document JSON evaluation target for `entry`.
    pub fn full_json(entry: impl Into<PathBuf>) -> Self {
        Self {
            entry: entry.into(),
            target: EvalTarget::FullJson,
        }
    }

    /// Create a lazy attribute-path projection target for `entry`.
    pub fn attr_path<I, S>(entry: impl Into<PathBuf>, segments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            entry: entry.into(),
            target: EvalTarget::attr_path(segments),
        }
    }

    /// Create a canonical selected-roots target for `entry`.
    pub fn selected_roots<I, S>(entry: impl Into<PathBuf>, roots: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            entry: entry.into(),
            target: EvalTarget::selected_roots(roots),
        }
    }
}

#[derive(Debug)]
#[derive(Serialize)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskCacheEntry {
    schema_version: String,
    nickel_version: String,
    cache_key: String,
    json_blake3: String,
    json: String,
}

#[derive(Debug)]
#[derive(Serialize)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskDepGraphIndex {
    schema_version: String,
    nickel_version: String,
    target_index_key: String,
    cache_key: String,
    entry_file: PathBuf,
    tracked_files: BTreeMap<PathBuf, String>,
    deps_blake3: String,
}

struct InputSnapshot {
    cache_key: String,
    target_index_key: String,
    canonical_entry: PathBuf,
    tracked_files: Vec<PathBuf>,
    file_digests: BTreeMap<PathBuf, [u8; 32]>,
}

enum DiskReadOutcome {
    Hit(String),
    NotFound,
    Corrupt,
}

enum DepGraphLookupOutcome {
    Hit {
        json: String,
        status: EvalCacheStatus,
        cache_key: String,
        tracked_files: Vec<PathBuf>,
    },
    Miss,
    Corrupt {
        failed_entry_key: Option<String>,
    },
}

enum JsonFrame {
    EnumVariant {
        tag: String,
    },
    Array {
        items: Vec<serde_json::Value>,
        remaining: Vec<Expr>,
    },
    Record {
        object: serde_json::Map<String, serde_json::Value>,
        current_key: String,
        remaining: Vec<(String, Expr)>,
    },
}

enum StepOutcome {
    Value(serde_json::Value),
    Descend(Expr),
}

/// Content-addressed two-tier incremental Nickel evaluation cache with a
/// persistent disk-backed BLAKE3 dependency-graph index and bounded parallel
/// batch evaluation.
#[derive(Debug)]
pub struct IncrementalEvalCache {
    memory: BTreeMap<String, String>,
    insertion_order: VecDeque<String>,
    max_memory_entries: u32,
    disk_dir: Option<PathBuf>,
    max_disk_entries: usize,
    max_disk_bytes: u64,
    stats: EvalCacheStats,
}

impl Default for IncrementalEvalCache {
    fn default() -> Self {
        Self::new()
    }
}

impl IncrementalEvalCache {
    /// Create an in-memory-only evaluation cache with the default entry bound.
    pub fn new() -> Self {
        Self {
            memory: BTreeMap::new(),
            insertion_order: VecDeque::new(),
            max_memory_entries: DEFAULT_MAX_MEMORY_ENTRIES,
            disk_dir: None,
            max_disk_entries: DEFAULT_MAX_DISK_ENTRIES,
            max_disk_bytes: DEFAULT_MAX_DISK_BYTES,
            stats: EvalCacheStats::default(),
        }
    }

    /// Create a two-tier cache backed by an in-memory map and a persistent disk directory.
    pub fn with_disk_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            disk_dir: Some(dir.into()),
            ..Self::new()
        }
    }

    /// Override the maximum number of entries held in the in-memory tier.
    pub fn with_max_memory_entries(mut self, max_entries: u32) -> Self {
        assert!(max_entries >= 1, "max_memory_entries must be at least 1");
        self.max_memory_entries = max_entries;
        self
    }

    /// Override the maximum number of `.json` cache files retained in `disk_dir`.
    pub fn with_max_disk_entries(mut self, max_entries: usize) -> Self {
        assert!(max_entries >= 1, "max_disk_entries must be at least 1");
        self.max_disk_entries = max_entries;
        self
    }

    /// Override the maximum cumulative bytes retained in `disk_dir`.
    pub fn with_max_disk_bytes(mut self, max_bytes: u64) -> Self {
        assert!(max_bytes >= 1, "max_disk_bytes must be at least 1");
        self.max_disk_bytes = max_bytes;
        self
    }

    /// Return the configured persistent disk cache directory, if any.
    pub fn disk_dir(&self) -> Option<&Path> {
        self.disk_dir.as_deref()
    }

    /// Return the number of entries currently cached in memory.
    pub fn memory_len(&self) -> u32 {
        u32::try_from(self.memory.len()).unwrap_or(self.max_memory_entries)
    }

    /// Return cache statistics collected by this instance.
    pub fn stats(&self) -> EvalCacheStats {
        self.stats
    }

    /// Evict all entries from the in-memory tier (leaves any disk cache intact).
    pub fn clear_memory(&mut self) {
        self.memory.clear();
        self.insertion_order.clear();
    }

    /// Return the on-disk cache file path for a valid 64-char hex BLAKE3 `cache_key`.
    pub fn cache_entry_path(&self, cache_key: &str) -> Option<PathBuf> {
        let dir = self.disk_dir.as_deref()?;
        if crate::parse_blake3_hex(cache_key).is_err() {
            return None;
        }
        Some(dir.join(format!("{cache_key}.json")))
    }

    /// Return the on-disk dependency-graph index file path for `(entry, import_paths, target)`.
    pub fn dep_graph_index_path(
        &self,
        entry: &Path,
        import_paths: &[OsString],
        target: &EvalTarget,
    ) -> Option<PathBuf> {
        let dir = self.disk_dir.as_deref()?;
        let canonical_entry = std::fs::canonicalize(entry).ok()?;
        let target_index_key = compute_target_index_key(&canonical_entry, import_paths, target).ok()?;
        Some(dir.join(format!("{DEP_GRAPH_PREFIX}{target_index_key}{DEP_GRAPH_SUFFIX}")))
    }

    /// Compute the canonical BLAKE3 cache key and sorted tracked file list without evaluating.
    pub fn compute_cache_key(
        entry: &Path,
        import_paths: &[OsString],
        target: &EvalTarget,
    ) -> Result<(String, Vec<PathBuf>), Error> {
        let snapshot = capture_input_snapshot(entry, import_paths, target, None)?;
        Ok((snapshot.cache_key, snapshot.tracked_files))
    }

    /// Evaluate `entry` to JSON using full-file mode, consulting memory and disk tiers first.
    pub fn eval_file_to_json(&mut self, entry: &Path, import_paths: &[OsString]) -> Result<CachedEvalResult, Error> {
        self.eval_file_with_target(entry, import_paths, &EvalTarget::FullJson)
    }

    /// Evaluate only the selected top-level root names from `entry` as a JSON object.
    pub fn eval_file_selected_roots(
        &mut self,
        entry: &Path,
        import_paths: &[OsString],
        roots: &[String],
    ) -> Result<CachedEvalResult, Error> {
        let target = EvalTarget::selected_roots(roots.iter().cloned());
        self.eval_file_with_target(entry, import_paths, &target)
    }

    /// Evaluate a single dot-separated attribute path from `entry` lazily.
    pub fn eval_file_attr_path(
        &mut self,
        entry: &Path,
        import_paths: &[OsString],
        segments: &[String],
    ) -> Result<CachedEvalResult, Error> {
        let target = EvalTarget::attr_path(segments.iter().cloned());
        self.eval_file_with_target(entry, import_paths, &target)
    }

    /// Evaluate a batch of independent `(entry, target)` requests concurrently using a
    /// bounded worker pool sharing one [`SharedImportCache`] so shared `.ncl` imports
    /// are parsed and BLAKE3-hashed at most once per batch.
    ///
    /// Returned results preserve exact caller input order and produce byte-identical
    /// JSON outputs to sequential evaluation.
    pub fn eval_batch_parallel(
        &mut self,
        targets: &[BatchEvalTarget],
        import_paths: &[OsString],
        max_workers: Option<usize>,
    ) -> Result<Vec<CachedEvalResult>, Error> {
        let (results, _stats) = self.eval_batch_parallel_with_stats(targets, import_paths, max_workers)?;
        Ok(results)
    }

    /// Same as [`Self::eval_batch_parallel`], also returning [`SharedImportCacheStats`]
    /// proving shared-import deduplication across the batch.
    pub fn eval_batch_parallel_with_stats(
        &mut self,
        targets: &[BatchEvalTarget],
        import_paths: &[OsString],
        max_workers: Option<usize>,
    ) -> Result<(Vec<CachedEvalResult>, SharedImportCacheStats), Error> {
        if targets.is_empty() {
            return Ok((Vec::new(), SharedImportCacheStats::default()));
        }

        let shared_imports = SharedImportCache::new();
        let default_workers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .clamp(1, MAX_PARALLEL_BATCH_WORKERS);
        let worker_count =
            max_workers.unwrap_or(default_workers).clamp(1, MAX_PARALLEL_BATCH_WORKERS).min(targets.len());

        struct BatchSlotOutcome {
            result: CachedEvalResult,
            snapshot_for_persist: Option<InputSnapshot>,
            corrupt_delta: u64,
        }

        enum BatchWorkerError {
            Io(std::io::Error),
            Boundary(String),
            Serde(String),
            Eval(String),
        }

        impl BatchWorkerError {
            fn from_error(err: Error) -> Self {
                match err {
                    Error::Io(io_err) => Self::Io(io_err),
                    Error::Boundary(msg) => Self::Boundary(msg),
                    Error::Serde(msg) => Self::Serde(msg),
                    other => Self::Eval(other.to_string()),
                }
            }

            fn into_error(self) -> Error {
                match self {
                    Self::Io(io_err) => Error::Io(io_err),
                    Self::Boundary(msg) | Self::Eval(msg) => Error::Boundary(msg),
                    Self::Serde(msg) => Error::Serde(msg),
                }
            }
        }

        // Snapshot read-only view of current memory map + disk_dir for concurrent workers.
        let memory_ref = &self.memory;
        let disk_dir_ref = self.disk_dir.as_deref();
        let shared_ref = &shared_imports;

        let eval_one = |item: &BatchEvalTarget| -> Result<BatchSlotOutcome, BatchWorkerError> {
            let mut corrupt_delta = 0_u64;
            let mut skip_corrupt_key: Option<String> = None;

            // Fast L2 dependency-graph lookup (ZERO Nickel TermParser calls!).
            if let Some(dir) = disk_dir_ref {
                match lookup_fast_depgraph_readonly(
                    dir,
                    memory_ref,
                    &item.entry,
                    import_paths,
                    &item.target,
                    Some(shared_ref),
                ) {
                    DepGraphLookupOutcome::Hit {
                        json,
                        status,
                        cache_key,
                        tracked_files,
                    } => {
                        return Ok(BatchSlotOutcome {
                            result: CachedEvalResult {
                                json,
                                status,
                                cache_key,
                                tracked_files,
                            },
                            snapshot_for_persist: None,
                            corrupt_delta,
                        });
                    }
                    DepGraphLookupOutcome::Corrupt { failed_entry_key } => {
                        corrupt_delta = corrupt_delta.saturating_add(1);
                        skip_corrupt_key = failed_entry_key;
                    }
                    DepGraphLookupOutcome::Miss => {}
                }
            }

            let Ok(snapshot) = capture_input_snapshot(&item.entry, import_paths, &item.target, Some(shared_ref)) else {
                let json =
                    eval_uncached(&item.entry, import_paths, &item.target).map_err(BatchWorkerError::from_error)?;
                let uncached_key = blake3::hash(json.as_bytes()).to_hex().to_string();
                return Ok(BatchSlotOutcome {
                    result: CachedEvalResult {
                        json,
                        status: EvalCacheStatus::Miss,
                        cache_key: uncached_key,
                        tracked_files: Vec::new(),
                    },
                    snapshot_for_persist: None,
                    corrupt_delta,
                });
            };

            if let Some(json) = memory_ref.get(&snapshot.cache_key).cloned() {
                return Ok(BatchSlotOutcome {
                    result: CachedEvalResult {
                        json,
                        status: EvalCacheStatus::HitMemory,
                        cache_key: snapshot.cache_key,
                        tracked_files: snapshot.tracked_files,
                    },
                    snapshot_for_persist: None,
                    corrupt_delta,
                });
            }

            if let Some(dir) = disk_dir_ref
                && skip_corrupt_key.as_deref() != Some(snapshot.cache_key.as_str())
                && dir_is_plain_or_missing(dir)
            {
                let entry_path = dir.join(format!("{}.json", snapshot.cache_key));
                match read_and_verify_disk_entry(&entry_path, &snapshot.cache_key) {
                    DiskReadOutcome::Hit(json) => {
                        return Ok(BatchSlotOutcome {
                            result: CachedEvalResult {
                                json,
                                status: EvalCacheStatus::HitDisk,
                                cache_key: snapshot.cache_key.clone(),
                                tracked_files: snapshot.tracked_files.clone(),
                            },
                            snapshot_for_persist: Some(snapshot),
                            corrupt_delta,
                        });
                    }
                    DiskReadOutcome::Corrupt => {
                        corrupt_delta = corrupt_delta.saturating_add(1);
                    }
                    DiskReadOutcome::NotFound => {}
                }
            }

            let json = eval_uncached(&item.entry, import_paths, &item.target).map_err(BatchWorkerError::from_error)?;
            let stable = capture_input_snapshot(&item.entry, import_paths, &item.target, None)
                .is_ok_and(|post| post.cache_key == snapshot.cache_key);
            let cache_key = snapshot.cache_key.clone();
            let tracked_files = snapshot.tracked_files.clone();

            Ok(BatchSlotOutcome {
                result: CachedEvalResult {
                    json,
                    status: EvalCacheStatus::Miss,
                    cache_key,
                    tracked_files,
                },
                snapshot_for_persist: stable.then_some(snapshot),
                corrupt_delta,
            })
        };

        let outcomes: Vec<BatchSlotOutcome> = if worker_count <= 1 {
            let mut seq = Vec::with_capacity(targets.len());
            for item in targets {
                seq.push(eval_one(item).map_err(BatchWorkerError::into_error)?);
            }
            seq
        } else {
            let next_idx = AtomicUsize::new(0);
            let failed = AtomicBool::new(false);
            let per_worker: Vec<Vec<(usize, Result<BatchSlotOutcome, BatchWorkerError>)>> =
                std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(worker_count);
                    for _ in 0..worker_count {
                        let next_ref = &next_idx;
                        let failed_ref = &failed;
                        let eval_ref = &eval_one;
                        handles.push(scope.spawn(move || {
                            let mut local = Vec::new();
                            loop {
                                if failed_ref.load(Ordering::Acquire) {
                                    break;
                                }
                                let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                                if idx >= targets.len() {
                                    break;
                                }
                                let res = eval_ref(&targets[idx]);
                                if res.is_err() {
                                    failed_ref.store(true, Ordering::Release);
                                }
                                local.push((idx, res));
                            }
                            local
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join().unwrap_or_else(|_| {
                                vec![(0, Err(BatchWorkerError::Boundary("parallel batch eval worker panicked".into())))]
                            })
                        })
                        .collect()
                });

            let mut slots: Vec<Option<Result<BatchSlotOutcome, BatchWorkerError>>> =
                (0..targets.len()).map(|_| None).collect();
            for chunk in per_worker {
                for (idx, res) in chunk {
                    if let Some(slot) = slots.get_mut(idx)
                        && (slot.is_none() || res.is_err())
                    {
                        *slot = Some(res);
                    }
                }
            }
            let mut ordered = Vec::with_capacity(targets.len());
            for slot in slots {
                match slot {
                    Some(Ok(outcome)) => ordered.push(outcome),
                    Some(Err(err)) => return Err(err.into_error()),
                    None => return Err(boundary("parallel batch eval dropped a target")),
                }
            }
            ordered
        };

        // Deterministically update stats, memory tier, and disk persistence in caller order.
        let mut results = Vec::with_capacity(outcomes.len());
        for outcome in outcomes {
            self.stats.corrupt_disk_entries = self.stats.corrupt_disk_entries.saturating_add(outcome.corrupt_delta);
            match outcome.result.status {
                EvalCacheStatus::HitMemory => {
                    self.stats.memory_hits = self.stats.memory_hits.saturating_add(1);
                }
                EvalCacheStatus::HitDisk => {
                    self.stats.disk_hits = self.stats.disk_hits.saturating_add(1);
                    self.insert_memory(outcome.result.cache_key.clone(), outcome.result.json.clone());
                    if let Some(snap) = outcome.snapshot_for_persist {
                        let _ = self.write_dep_graph_index(&snap);
                    }
                }
                EvalCacheStatus::Miss => {
                    self.stats.misses = self.stats.misses.saturating_add(1);
                    if let Some(snap) = outcome.snapshot_for_persist {
                        self.insert_memory(snap.cache_key.clone(), outcome.result.json.clone());
                        if self.write_disk_entry(&snap.cache_key, &outcome.result.json).is_err()
                            || self.write_dep_graph_index(&snap).is_err()
                        {
                            self.stats.disk_write_errors = self.stats.disk_write_errors.saturating_add(1);
                        }
                    }
                }
            }
            results.push(outcome.result);
        }

        Ok((results, shared_imports.stats()))
    }

    /// Lock-free read-only lookup across in-memory and disk tiers for a precomputed cache key.
    pub(crate) fn lookup_readonly(&self, cache_key: &str) -> Option<(String, EvalCacheStatus)> {
        if let Some(json) = self.memory.get(cache_key) {
            return Some((json.clone(), EvalCacheStatus::HitMemory));
        }
        let dir = self.disk_dir.as_deref()?;
        if !dir_is_plain_or_missing(dir) {
            return None;
        }
        let path = self.cache_entry_path(cache_key)?;
        match read_and_verify_disk_entry(&path, cache_key) {
            DiskReadOutcome::Hit(json) => Some((json, EvalCacheStatus::HitDisk)),
            DiskReadOutcome::NotFound | DiskReadOutcome::Corrupt => None,
        }
    }

    /// Fast read-only L2 dependency-graph lookup without parsing Nickel ASTs.
    pub(crate) fn try_fast_depgraph_disk_hit(
        &self,
        entry: &Path,
        import_paths: &[OsString],
        target: &EvalTarget,
        shared: Option<&SharedImportCache>,
    ) -> Option<(String, String, Vec<PathBuf>)> {
        let dir = self.disk_dir.as_deref()?;
        match lookup_fast_depgraph_readonly(dir, &self.memory, entry, import_paths, target, shared) {
            DepGraphLookupOutcome::Hit {
                json,
                cache_key,
                tracked_files,
                ..
            } => Some((json, cache_key, tracked_files)),
            DepGraphLookupOutcome::Miss | DepGraphLookupOutcome::Corrupt { .. } => None,
        }
    }

    /// Best-effort atomic disk persistence safe for concurrent callers sharing `&self`.
    pub(crate) fn persist_disk_if_configured(&self, cache_key: &str, json: &str) {
        let _ = self.write_disk_entry(cache_key, json);
    }

    /// Best-effort atomic persistence of both content-addressed entry and L2 dep-graph index.
    pub(crate) fn persist_depgraph_snapshot(
        &self,
        entry: &Path,
        import_paths: &[OsString],
        target: &EvalTarget,
        json: &str,
        shared: Option<&SharedImportCache>,
    ) {
        if self.disk_dir.is_none() {
            return;
        }
        if let Ok(snap) = capture_input_snapshot(entry, import_paths, target, shared) {
            let _ = self.write_disk_entry(&snap.cache_key, json);
            let _ = self.write_dep_graph_index(&snap);
        }
    }

    /// Evaluate `entry` to JSON and deserialize into `T`, returning both value and cache metadata.
    pub fn eval_file_and_deserialize<T: DeserializeOwned>(
        &mut self,
        entry: &Path,
        import_paths: &[OsString],
    ) -> Result<(T, CachedEvalResult), Error> {
        let result = self.eval_file_to_json(entry, import_paths)?;
        let value = serde_json::from_str(&result.json).map_err(|err| Error::Serde(err.to_string()))?;
        Ok((value, result))
    }

    /// Evaluate `entry` under `target`, returning a memory hit, disk hit, or fresh evaluation.
    ///
    /// When `disk_dir` is configured, probes the persistent BLAKE3 dependency-graph index
    /// first so unchanged warm runs hit L2 cache in milliseconds with zero Nickel parsing.
    pub fn eval_file_with_target(
        &mut self,
        entry: &Path,
        import_paths: &[OsString],
        target: &EvalTarget,
    ) -> Result<CachedEvalResult, Error> {
        let mut skip_corrupt_entry_key: Option<String> = None;

        // Fast L2 dependency-graph index lookup: verifies recorded transitive file BLAKE3
        // digests directly without running Nickel's TermParser!
        if let Some(dir) = self.disk_dir.as_deref() {
            match lookup_fast_depgraph_readonly(dir, &self.memory, entry, import_paths, target, None) {
                DepGraphLookupOutcome::Hit {
                    json,
                    status,
                    cache_key,
                    tracked_files,
                } => {
                    match status {
                        EvalCacheStatus::HitMemory => {
                            self.stats.memory_hits = self.stats.memory_hits.saturating_add(1);
                        }
                        EvalCacheStatus::HitDisk => {
                            self.insert_memory(cache_key.clone(), json.clone());
                            self.stats.disk_hits = self.stats.disk_hits.saturating_add(1);
                        }
                        EvalCacheStatus::Miss => {}
                    }
                    return Ok(CachedEvalResult {
                        json,
                        status,
                        cache_key,
                        tracked_files,
                    });
                }
                DepGraphLookupOutcome::Corrupt { failed_entry_key } => {
                    self.stats.corrupt_disk_entries = self.stats.corrupt_disk_entries.saturating_add(1);
                    skip_corrupt_entry_key = failed_entry_key;
                }
                DepGraphLookupOutcome::Miss => {}
            }
        }

        let Ok(snapshot) = capture_input_snapshot(entry, import_paths, target, None) else {
            // Fail closed on any dependency discovery or file-read error: bypass both
            // cache tiers and let Nickel produce the genuine eval or IO error (or
            // evaluate uncached if the dependency closure is outside watch bounds).
            let json = eval_uncached(entry, import_paths, target)?;
            self.stats.misses = self.stats.misses.saturating_add(1);
            let uncached_key = blake3::hash(json.as_bytes()).to_hex().to_string();
            return Ok(CachedEvalResult {
                json,
                status: EvalCacheStatus::Miss,
                cache_key: uncached_key,
                tracked_files: Vec::new(),
            });
        };

        if let Some(json) = self.memory.get(&snapshot.cache_key).cloned() {
            self.stats.memory_hits = self.stats.memory_hits.saturating_add(1);
            return Ok(CachedEvalResult {
                json,
                status: EvalCacheStatus::HitMemory,
                cache_key: snapshot.cache_key,
                tracked_files: snapshot.tracked_files,
            });
        }

        if skip_corrupt_entry_key.as_deref() != Some(snapshot.cache_key.as_str())
            && let Some(disk_hit) = self.try_read_disk(&snapshot.cache_key)
        {
            self.insert_memory(snapshot.cache_key.clone(), disk_hit.clone());
            self.stats.disk_hits = self.stats.disk_hits.saturating_add(1);
            let _ = self.write_dep_graph_index(&snapshot);
            return Ok(CachedEvalResult {
                json: disk_hit,
                status: EvalCacheStatus::HitDisk,
                cache_key: snapshot.cache_key,
                tracked_files: snapshot.tracked_files,
            });
        }

        let json = eval_uncached(entry, import_paths, target)?;
        self.stats.misses = self.stats.misses.saturating_add(1);

        // Guard against concurrent edits during evaluation: only admit the result
        // into memory and disk if the input snapshot still matches pre-eval.
        if let Ok(post_snapshot) = capture_input_snapshot(entry, import_paths, target, None)
            && post_snapshot.cache_key == snapshot.cache_key
        {
            self.insert_memory(snapshot.cache_key.clone(), json.clone());
            if self.write_disk_entry(&snapshot.cache_key, &json).is_err()
                || self.write_dep_graph_index(&snapshot).is_err()
            {
                self.stats.disk_write_errors = self.stats.disk_write_errors.saturating_add(1);
            }
        }

        Ok(CachedEvalResult {
            json,
            status: EvalCacheStatus::Miss,
            cache_key: snapshot.cache_key,
            tracked_files: snapshot.tracked_files,
        })
    }

    fn insert_memory(&mut self, cache_key: String, json: String) {
        let max_entries = usize::try_from(self.max_memory_entries).unwrap_or(1);
        assert!(max_entries >= 1, "max_memory_entries must be at least 1");

        if let Some(existing) = self.memory.get_mut(&cache_key) {
            *existing = json;
            return;
        }
        while self.memory.len() >= max_entries {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            self.memory.remove(&oldest);
        }
        self.insertion_order.push_back(cache_key.clone());
        self.memory.insert(cache_key, json);
        debug_assert!(self.memory.len() <= max_entries);
    }

    fn try_read_disk(&mut self, cache_key: &str) -> Option<String> {
        let dir = self.disk_dir.as_deref()?;
        if !dir_is_plain_or_missing(dir) {
            self.stats.corrupt_disk_entries = self.stats.corrupt_disk_entries.saturating_add(1);
            return None;
        }
        let path = self.cache_entry_path(cache_key)?;
        match read_and_verify_disk_entry(&path, cache_key) {
            DiskReadOutcome::Hit(json) => Some(json),
            DiskReadOutcome::NotFound => None,
            DiskReadOutcome::Corrupt => {
                self.stats.corrupt_disk_entries = self.stats.corrupt_disk_entries.saturating_add(1);
                None
            }
        }
    }

    fn write_disk_entry(&self, cache_key: &str, json: &str) -> std::io::Result<()> {
        assert!(crate::parse_blake3_hex(cache_key).is_ok(), "disk cache key must be valid BLAKE3 hex");
        let Some(dir) = self.disk_dir.as_deref() else {
            return Ok(());
        };
        let Some(final_path) = self.cache_entry_path(cache_key) else {
            return Ok(());
        };
        ensure_safe_disk_dir(dir)?;
        reject_symlink_target(&final_path)?;

        let payload = DiskCacheEntry {
            schema_version: EVAL_CACHE_SCHEMA_VERSION.to_string(),
            nickel_version: EMBEDDED_NICKEL_VERSION.to_string(),
            cache_key: cache_key.to_string(),
            json_blake3: blake3::hash(json.as_bytes()).to_hex().to_string(),
            json: json.to_string(),
        };
        let serialized = serde_json::to_vec(&payload).map_err(std::io::Error::other)?;
        let Ok(serialized_bytes) = u64::try_from(serialized.len()) else {
            return Ok(());
        };
        if serialized_bytes > MAX_CACHE_ENTRY_BYTES {
            return Ok(());
        }

        atomic_write_json(dir, &final_path, &cache_key[..16], &serialized)?;
        let _ = prune_disk_cache(dir, self.max_disk_entries, self.max_disk_bytes, &final_path);
        Ok(())
    }

    fn write_dep_graph_index(&self, snapshot: &InputSnapshot) -> std::io::Result<()> {
        let Some(dir) = self.disk_dir.as_deref() else {
            return Ok(());
        };
        if snapshot.file_digests.is_empty() || snapshot.file_digests.len() > MAX_DEP_GRAPH_TRACKED_FILES {
            return Ok(());
        }
        ensure_safe_disk_dir(dir)?;
        let final_path = dir.join(format!("{DEP_GRAPH_PREFIX}{}{DEP_GRAPH_SUFFIX}", snapshot.target_index_key));
        reject_symlink_target(&final_path)?;

        let tracked_files: BTreeMap<PathBuf, String> = snapshot
            .file_digests
            .iter()
            .map(|(path, digest)| (path.clone(), blake3::Hash::from_bytes(*digest).to_hex().to_string()))
            .collect();
        let deps_blake3 = compute_dep_graph_deps_blake3(&snapshot.canonical_entry, &tracked_files);

        let index = DiskDepGraphIndex {
            schema_version: DEP_GRAPH_INDEX_SCHEMA_VERSION.to_string(),
            nickel_version: EMBEDDED_NICKEL_VERSION.to_string(),
            target_index_key: snapshot.target_index_key.clone(),
            cache_key: snapshot.cache_key.clone(),
            entry_file: snapshot.canonical_entry.clone(),
            tracked_files,
            deps_blake3,
        };
        let serialized = serde_json::to_vec(&index).map_err(std::io::Error::other)?;
        let Ok(serialized_bytes) = u64::try_from(serialized.len()) else {
            return Ok(());
        };
        if serialized_bytes > MAX_DEP_GRAPH_INDEX_BYTES {
            return Ok(());
        }

        atomic_write_json(dir, &final_path, &snapshot.target_index_key[..16], &serialized)?;
        let _ = prune_disk_cache(dir, self.max_disk_entries, self.max_disk_bytes, &final_path);
        Ok(())
    }
}

fn dir_is_plain_or_missing(dir: &Path) -> bool {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => !meta.file_type().is_symlink() && meta.file_type().is_dir(),
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    }
}

fn ensure_safe_disk_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("refusing to use symlink eval cache dir '{}'", dir.display()),
                ));
            }
            if !meta.file_type().is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("eval cache dir '{}' is not a directory", dir.display()),
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir)?;
            let meta = std::fs::symlink_metadata(dir)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("eval cache dir '{}' failed post-create validation", dir.display()),
                ));
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn reject_symlink_target(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing to follow symlink cache file '{}'", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn atomic_write_json(dir: &Path, final_path: &Path, prefix: &str, serialized: &[u8]) -> std::io::Result<()> {
    let nonce = TEMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".tmp-{prefix}-{}-{nonce}.json", std::process::id());
    let tmp_path = dir.join(tmp_name);
    debug_assert!(tmp_path.parent() == final_path.parent(), "temp file must share target dir");

    let write_result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp_path)?;
        file.write_all(serialized)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, final_path)?;
        Ok(())
    })();

    if let Err(write_err) = write_result {
        if let Err(cleanup_err) = std::fs::remove_file(&tmp_path)
            && cleanup_err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(write_err);
        }
        return Err(write_err);
    }
    Ok(())
}

fn prune_disk_cache(dir: &Path, max_entries: usize, max_bytes: u64, keep_path: &Path) -> std::io::Result<()> {
    let mut files: Vec<(u128, String, PathBuf, u64)> = Vec::new();
    let mut total_bytes = 0_u64;

    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".json") || name.starts_with(".tmp-") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let len = meta.len();
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
        total_bytes = total_bytes.saturating_add(len);
        files.push((mtime, name.to_string(), path, len));
    }

    if files.len() <= max_entries && total_bytes <= max_bytes {
        return Ok(());
    }

    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut remaining = files.len();
    for (_, _, path, len) in files {
        if remaining <= max_entries && total_bytes <= max_bytes {
            break;
        }
        if path == keep_path {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            remaining = remaining.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
    Ok(())
}

fn lookup_fast_depgraph_readonly(
    dir: &Path,
    memory: &BTreeMap<String, String>,
    entry: &Path,
    import_paths: &[OsString],
    target: &EvalTarget,
    shared: Option<&SharedImportCache>,
) -> DepGraphLookupOutcome {
    if !dir_is_plain_or_missing(dir) {
        return DepGraphLookupOutcome::Corrupt { failed_entry_key: None };
    }
    let Ok(canonical_entry) = std::fs::canonicalize(entry) else {
        return DepGraphLookupOutcome::Miss;
    };
    let Ok(target_index_key) = compute_target_index_key(&canonical_entry, import_paths, target) else {
        return DepGraphLookupOutcome::Miss;
    };
    let index_path = dir.join(format!("{DEP_GRAPH_PREFIX}{target_index_key}{DEP_GRAPH_SUFFIX}"));

    let meta = match std::fs::symlink_metadata(&index_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return DepGraphLookupOutcome::Miss,
        Err(_) => return DepGraphLookupOutcome::Corrupt { failed_entry_key: None },
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return DepGraphLookupOutcome::Corrupt { failed_entry_key: None };
    }

    let file = match File::open(&index_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return DepGraphLookupOutcome::Miss,
        Err(_) => return DepGraphLookupOutcome::Corrupt { failed_entry_key: None },
    };
    let mut bytes = Vec::new();
    if file.take(MAX_DEP_GRAPH_INDEX_BYTES.saturating_add(1)).read_to_end(&mut bytes).is_err() {
        return DepGraphLookupOutcome::Corrupt { failed_entry_key: None };
    }
    let Ok(read_len) = u64::try_from(bytes.len()) else {
        return DepGraphLookupOutcome::Corrupt { failed_entry_key: None };
    };
    if read_len == 0 || read_len > MAX_DEP_GRAPH_INDEX_BYTES {
        return DepGraphLookupOutcome::Corrupt { failed_entry_key: None };
    }

    let index: DiskDepGraphIndex = match serde_json::from_slice(&bytes) {
        Ok(idx) => idx,
        Err(_) => return DepGraphLookupOutcome::Corrupt { failed_entry_key: None },
    };

    if index.schema_version != DEP_GRAPH_INDEX_SCHEMA_VERSION
        || index.nickel_version != EMBEDDED_NICKEL_VERSION
        || index.target_index_key != target_index_key
        || index.entry_file != canonical_entry
        || crate::parse_blake3_hex(&index.cache_key).is_err()
        || crate::parse_blake3_hex(&index.deps_blake3).is_err()
        || index.tracked_files.is_empty()
        || index.tracked_files.len() > MAX_DEP_GRAPH_TRACKED_FILES
    {
        return DepGraphLookupOutcome::Corrupt { failed_entry_key: None };
    }

    if compute_dep_graph_deps_blake3(&index.entry_file, &index.tracked_files) != index.deps_blake3 {
        return DepGraphLookupOutcome::Corrupt { failed_entry_key: None };
    }

    // Fail closed if a new local file could shadow an imported file from import_paths.
    if has_shadowed_import(&canonical_entry, &index.tracked_files) {
        return DepGraphLookupOutcome::Miss;
    }

    // Re-verify EVERY tracked dependency file's BLAKE3 digest in O(files) with ZERO Nickel parsing.
    let mut remaining_bytes = MAX_CACHE_TOTAL_SOURCE_BYTES;
    for (dep_path, expected_hex) in &index.tracked_files {
        if crate::parse_blake3_hex(expected_hex).is_err() {
            return DepGraphLookupOutcome::Corrupt { failed_entry_key: None };
        }
        let limit = remaining_bytes.min(MAX_CACHE_FILE_BYTES);
        let current_hash = if let Some(shared_cache) = shared {
            let Ok(limit_usize) = usize::try_from(limit) else {
                return DepGraphLookupOutcome::Miss;
            };
            match shared_cache.hash_file_only(dep_path, limit_usize) {
                Ok((digest, len)) => {
                    let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
                    if len_u64 > remaining_bytes {
                        return DepGraphLookupOutcome::Miss;
                    }
                    remaining_bytes = remaining_bytes.saturating_sub(len_u64);
                    blake3::Hash::from_bytes(digest).to_hex().to_string()
                }
                Err(_) => return DepGraphLookupOutcome::Miss,
            }
        } else {
            let Ok(f) = File::open(dep_path) else {
                return DepGraphLookupOutcome::Miss;
            };
            let Ok(fmeta) = f.metadata() else {
                return DepGraphLookupOutcome::Miss;
            };
            if !fmeta.is_file() || fmeta.len() > limit {
                return DepGraphLookupOutcome::Miss;
            }
            let mut buf = Vec::with_capacity(usize::try_from(fmeta.len()).unwrap_or(0));
            if f.take(limit.saturating_add(1)).read_to_end(&mut buf).is_err() {
                return DepGraphLookupOutcome::Miss;
            }
            let Ok(len_u64) = u64::try_from(buf.len()) else {
                return DepGraphLookupOutcome::Miss;
            };
            if len_u64 > limit {
                return DepGraphLookupOutcome::Miss;
            }
            remaining_bytes = remaining_bytes.saturating_sub(len_u64);
            blake3::hash(&buf).to_hex().to_string()
        };

        if current_hash != *expected_hex {
            return DepGraphLookupOutcome::Miss;
        }
    }

    let tracked_files: Vec<PathBuf> = index.tracked_files.into_keys().collect();
    if let Some(json) = memory.get(&index.cache_key).cloned() {
        return DepGraphLookupOutcome::Hit {
            json,
            status: EvalCacheStatus::HitMemory,
            cache_key: index.cache_key,
            tracked_files,
        };
    }

    let entry_path = dir.join(format!("{}.json", index.cache_key));
    match read_and_verify_disk_entry(&entry_path, &index.cache_key) {
        DiskReadOutcome::Hit(json) => DepGraphLookupOutcome::Hit {
            json,
            status: EvalCacheStatus::HitDisk,
            cache_key: index.cache_key,
            tracked_files,
        },
        DiskReadOutcome::NotFound => DepGraphLookupOutcome::Miss,
        DiskReadOutcome::Corrupt => DepGraphLookupOutcome::Corrupt {
            failed_entry_key: Some(index.cache_key),
        },
    }
}

fn has_shadowed_import(canonical_entry: &Path, tracked_files: &BTreeMap<PathBuf, String>) -> bool {
    let Some(entry_dir) = canonical_entry.parent() else {
        return false;
    };
    for tracked in tracked_files.keys() {
        if tracked == canonical_entry || tracked.parent() == Some(entry_dir) {
            continue;
        }
        if let Some(file_name) = tracked.file_name() {
            let shadow_candidate = entry_dir.join(file_name);
            if shadow_candidate.exists() && !tracked_files.contains_key(&shadow_candidate) {
                return true;
            }
        }
    }
    false
}

fn compute_dep_graph_deps_blake3(canonical_entry: &Path, tracked_files: &BTreeMap<PathBuf, String>) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(DEP_GRAPH_INDEX_SCHEMA_VERSION.as_bytes());
    hasher.update(b"\0");
    hasher.update(canonical_entry.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    let count = u64::try_from(tracked_files.len()).unwrap_or(u64::MAX);
    hasher.update(&count.to_le_bytes());
    for (path, digest) in tracked_files {
        let plen = u64::try_from(path.as_os_str().as_encoded_bytes().len()).unwrap_or(u64::MAX);
        hasher.update(&plen.to_le_bytes());
        hasher.update(path.as_os_str().as_encoded_bytes());
        hasher.update(b"\0");
        hasher.update(digest.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

fn compute_target_index_key(
    canonical_entry: &Path,
    import_paths: &[OsString],
    target: &EvalTarget,
) -> Result<String, Error> {
    let mut hasher = blake3::Hasher::new();
    hash_part(&mut hasher, DEP_GRAPH_INDEX_SCHEMA_VERSION.as_bytes())?;
    hash_domain_and_stdlib(&mut hasher)?;
    hash_paths(&mut hasher, canonical_entry, import_paths)?;
    hash_target(&mut hasher, target)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn disk_entry_header_matches(entry: &DiskCacheEntry, expected_cache_key: &str) -> bool {
    if entry.schema_version != EVAL_CACHE_SCHEMA_VERSION {
        return false;
    }
    if entry.nickel_version != EMBEDDED_NICKEL_VERSION {
        return false;
    }
    if entry.cache_key != expected_cache_key {
        return false;
    }
    crate::parse_blake3_hex(&entry.json_blake3).is_ok()
}

fn read_and_verify_disk_entry(path: &Path, expected_cache_key: &str) -> DiskReadOutcome {
    assert!(crate::parse_blake3_hex(expected_cache_key).is_ok(), "expected cache key must be valid BLAKE3 hex");

    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return DiskReadOutcome::NotFound,
        Err(_) => return DiskReadOutcome::Corrupt,
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return DiskReadOutcome::Corrupt;
    }

    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return DiskReadOutcome::NotFound,
        Err(_) => return DiskReadOutcome::Corrupt,
    };

    let mut bytes = Vec::new();
    if file.take(MAX_CACHE_ENTRY_BYTES.saturating_add(1)).read_to_end(&mut bytes).is_err() {
        return DiskReadOutcome::Corrupt;
    }
    let Ok(read_bytes) = u64::try_from(bytes.len()) else {
        return DiskReadOutcome::Corrupt;
    };
    if read_bytes == 0 || read_bytes > MAX_CACHE_ENTRY_BYTES {
        return DiskReadOutcome::Corrupt;
    }
    debug_assert!(read_bytes <= MAX_CACHE_ENTRY_BYTES, "disk cache entry read exceeded byte bound");

    let entry: DiskCacheEntry = match serde_json::from_slice(&bytes) {
        Ok(entry) => entry,
        Err(_) => return DiskReadOutcome::Corrupt,
    };

    if !disk_entry_header_matches(&entry, expected_cache_key) {
        return DiskReadOutcome::Corrupt;
    }

    let actual_json_digest = blake3::hash(entry.json.as_bytes()).to_hex();
    if actual_json_digest.as_str() != entry.json_blake3 {
        return DiskReadOutcome::Corrupt;
    }

    DiskReadOutcome::Hit(entry.json)
}

fn eval_uncached(entry: &Path, import_paths: &[OsString], target: &EvalTarget) -> Result<String, Error> {
    let expr = match target {
        EvalTarget::FullJson => evaluate(entry, import_paths)?,
        EvalTarget::SelectedRoots { .. } => {
            let roots = target
                .canonical_selected_roots()
                .ok_or_else(|| boundary("selected roots target missing root list"))?;
            eval_selected_roots_expr(entry, import_paths, &roots)?
        }
        EvalTarget::AttrPath { segments } => {
            return evaluate_attr_to_canonical_json(entry, import_paths, segments);
        }
    };
    expr_to_canonical_json(&expr)
}

fn eval_selected_roots_expr(entry: &Path, import_paths: &[OsString], roots: &[String]) -> Result<Expr, Error> {
    assert!(!entry.as_os_str().is_empty(), "entry path must not be empty");
    if roots.is_empty() {
        return Err(boundary("selected roots target must contain at least one root name"));
    }

    let source = std::fs::read_to_string(entry)?;
    let mut projection = String::with_capacity(source.len().saturating_add(128));
    projection.push_str("let __mantle_eval_cache_root = (\n");
    projection.push_str(&source);
    projection.push_str("\n) in {\n");
    for root in roots {
        let quoted = nickel_lang_core::pretty::ident_quoted(root.as_str());
        projection.push_str("  ");
        projection.push_str(&quoted);
        projection.push_str(" = __mantle_eval_cache_root.");
        projection.push_str(&quoted);
        projection.push_str(",\n");
    }
    projection.push('}');
    debug_assert!(!projection.is_empty(), "root projection source must not be empty");

    let request = EvalRequest {
        source: &projection,
        import_paths: import_paths_for_file(entry, import_paths),
        source_name: entry.display().to_string(),
    };
    default_backend().eval(request)
}

/// Evaluate `entry` and serialize the reduced Nickel value to canonical JSON,
/// preserving Nickel 1.18 enum variants with payloads.
pub fn evaluate_to_canonical_json(entry: &Path, import_paths: &[OsString]) -> Result<String, Error> {
    assert!(!entry.as_os_str().is_empty(), "entry path must not be empty");
    let expr = evaluate(entry, import_paths)?;
    expr_to_canonical_json(&expr)
}

/// Evaluate a projected attribute path (`attr_segments`) from `entry` lazily
/// and serialize the reduced value to canonical JSON.
pub fn evaluate_attr_to_canonical_json(
    entry: &Path,
    import_paths: &[OsString],
    attr_segments: &[String],
) -> Result<String, Error> {
    assert!(!entry.as_os_str().is_empty(), "entry path must not be empty");
    let source = std::fs::read_to_string(entry)?;
    eval_attr_source_to_canonical_json(entry, &source, import_paths, attr_segments)
}

/// Evaluate a projected attribute path from already-loaded `source` bytes.
pub(crate) fn eval_attr_source_to_canonical_json(
    entry: &Path,
    source: &str,
    import_paths: &[OsString],
    attr_segments: &[String],
) -> Result<String, Error> {
    assert!(!entry.as_os_str().is_empty(), "entry path must not be empty");
    if attr_segments.is_empty() {
        return Err(boundary("attribute projection path must contain at least one segment"));
    }
    for segment in attr_segments {
        if segment.is_empty() {
            return Err(boundary("attribute projection path segment must not be empty"));
        }
    }

    let mut projection = String::with_capacity(source.len().saturating_add(64));
    projection.push_str("(\n");
    projection.push_str(source);
    projection.push_str("\n)");
    for segment in attr_segments {
        let quoted = nickel_lang_core::pretty::ident_quoted(segment.as_str());
        projection.push('.');
        projection.push_str(&quoted);
    }
    debug_assert!(!projection.is_empty(), "attribute projection source must not be empty");

    let request = EvalRequest {
        source: &projection,
        import_paths: import_paths_for_file(entry, import_paths),
        source_name: entry.display().to_string(),
    };
    let expr = default_backend().eval(request)?;
    expr_to_canonical_json(&expr)
}

/// Serialize a deeply evaluated Nickel [`Expr`] to deterministic JSON.
///
/// Unlike Nickel's built-in `Context::expr_to_json`, this preserves Nickel 1.18
/// enum variants with payloads (`'Drv dep`, `'Output { ... }`, `'Url { ... }`)
/// using externally-tagged single-key JSON objects (`{"Drv": ...}`), matching
/// `crunch-glue`'s ADT deserializer.
pub fn expr_to_canonical_json(expr: &Expr) -> Result<String, Error> {
    let value = expr_to_json_value(expr)?;
    serde_json::to_string(&value).map_err(|err| Error::Serde(err.to_string()))
}

pub(crate) fn expr_to_json_value(root: &Expr) -> Result<serde_json::Value, Error> {
    let mut stack: Vec<JsonFrame> = Vec::with_capacity(MAX_JSON_EXPORT_DEPTH);
    let mut current = root.clone();

    for visited_nodes in 1..=MAX_JSON_EXPORT_NODES {
        debug_assert!(stack.len() <= MAX_JSON_EXPORT_DEPTH, "JSON export stack exceeded depth bound");

        let produced = match step_expr(&current, &mut stack)? {
            StepOutcome::Descend(next) => {
                current = next;
                continue;
            }
            StepOutcome::Value(value) => value,
        };

        match unwind_stack(produced, &mut stack) {
            StepOutcome::Descend(next) => current = next,
            StepOutcome::Value(value) => {
                assert!(visited_nodes <= MAX_JSON_EXPORT_NODES, "JSON export visited count within bound");
                return Ok(value);
            }
        }
    }

    Err(boundary("evaluated Nickel expression exceeds maximum JSON node budget"))
}

fn unwind_stack(mut produced: serde_json::Value, stack: &mut Vec<JsonFrame>) -> StepOutcome {
    while let Some(frame) = stack.pop() {
        match unwind_frame(frame, produced, stack) {
            StepOutcome::Descend(next) => return StepOutcome::Descend(next),
            StepOutcome::Value(value) => produced = value,
        }
    }
    StepOutcome::Value(produced)
}

fn step_expr(expr: &Expr, stack: &mut Vec<JsonFrame>) -> Result<StepOutcome, Error> {
    if expr.is_null() {
        return Ok(StepOutcome::Value(serde_json::Value::Null));
    }
    if let Some(boolean) = expr.as_bool() {
        return Ok(StepOutcome::Value(serde_json::Value::Bool(boolean)));
    }
    if let Some(number) = expr.as_number() {
        return Ok(StepOutcome::Value(convert_number(&number)?));
    }
    if let Some(text) = expr.as_str() {
        return Ok(StepOutcome::Value(serde_json::Value::String(text.to_owned())));
    }
    if let Some(tag) = expr.as_enum_tag() {
        return Ok(StepOutcome::Value(serde_json::Value::String(tag.to_owned())));
    }
    step_compound_expr(expr, stack)
}

fn convert_number(number: &nickel_lang::Number<'_>) -> Result<serde_json::Value, Error> {
    if let Some(int) = number.as_i64() {
        return Ok(serde_json::Value::Number(int.into()));
    }
    let float = number.as_f64();
    let json_num = serde_json::Number::from_f64(float)
        .ok_or_else(|| boundary("non-finite Nickel number cannot be exported to JSON"))?;
    Ok(serde_json::Value::Number(json_num))
}

fn step_compound_expr(expr: &Expr, stack: &mut Vec<JsonFrame>) -> Result<StepOutcome, Error> {
    assert!(stack.len() <= MAX_JSON_EXPORT_DEPTH, "JSON export depth invariant violated");

    if let Some((tag, payload)) = expr.as_enum_variant() {
        if stack.len() >= MAX_JSON_EXPORT_DEPTH {
            return Err(boundary("evaluated Nickel expression exceeds maximum JSON nesting depth"));
        }
        stack.push(JsonFrame::EnumVariant { tag: tag.to_owned() });
        return Ok(StepOutcome::Descend(payload));
    }
    if let Some(array) = expr.as_array() {
        if array.is_empty() {
            return Ok(StepOutcome::Value(serde_json::Value::Array(Vec::new())));
        }
        if stack.len() >= MAX_JSON_EXPORT_DEPTH {
            return Err(boundary("evaluated Nickel expression exceeds maximum JSON nesting depth"));
        }
        let mut remaining: Vec<Expr> = Vec::with_capacity(array.len());
        for item in array.iter() {
            remaining.push(item);
        }
        remaining.reverse();
        let first = remaining.pop().ok_or_else(|| boundary("non-empty Nickel array yielded no first element"))?;
        let items = Vec::with_capacity(array.len());
        stack.push(JsonFrame::Array { items, remaining });
        return Ok(StepOutcome::Descend(first));
    }
    if let Some(record) = expr.as_record() {
        let mut remaining: Vec<(String, Expr)> = Vec::with_capacity(record.len());
        for (key, value) in record.iter() {
            if let Some(field_expr) = value {
                remaining.push((key.to_owned(), field_expr));
            }
        }
        if remaining.is_empty() {
            return Ok(StepOutcome::Value(serde_json::Value::Object(serde_json::Map::new())));
        }
        if stack.len() >= MAX_JSON_EXPORT_DEPTH {
            return Err(boundary("evaluated Nickel expression exceeds maximum JSON nesting depth"));
        }
        remaining.reverse();
        let (first_key, first_expr) =
            remaining.pop().ok_or_else(|| boundary("non-empty Nickel record yielded no first field"))?;
        let object = serde_json::Map::with_capacity(record.len());
        stack.push(JsonFrame::Record {
            object,
            current_key: first_key,
            remaining,
        });
        return Ok(StepOutcome::Descend(first_expr));
    }

    debug_assert!(!expr.is_record() && !expr.is_array(), "compound cases handled above");
    Err(boundary("evaluated Nickel expression cannot be serialized to JSON"))
}

fn unwind_frame(frame: JsonFrame, value: serde_json::Value, stack: &mut Vec<JsonFrame>) -> StepOutcome {
    match frame {
        JsonFrame::EnumVariant { tag } => {
            let mut object = serde_json::Map::with_capacity(1);
            object.insert(tag, value);
            StepOutcome::Value(serde_json::Value::Object(object))
        }
        JsonFrame::Array {
            mut items,
            mut remaining,
        } => {
            items.push(value);
            if let Some(next) = remaining.pop() {
                stack.push(JsonFrame::Array { items, remaining });
                StepOutcome::Descend(next)
            } else {
                StepOutcome::Value(serde_json::Value::Array(items))
            }
        }
        JsonFrame::Record {
            mut object,
            current_key,
            mut remaining,
        } => {
            object.insert(current_key, value);
            if let Some((next_key, next_expr)) = remaining.pop() {
                stack.push(JsonFrame::Record {
                    object,
                    current_key: next_key,
                    remaining,
                });
                StepOutcome::Descend(next_expr)
            } else {
                StepOutcome::Value(serde_json::Value::Object(object))
            }
        }
    }
}

pub(crate) fn capture_base_key_hasher(
    entry: &Path,
    import_paths: &[OsString],
) -> Result<(blake3::Hasher, Vec<PathBuf>), Error> {
    let (hasher, _canonical_entry, file_digests) = capture_base_key_hasher_with_digests(entry, import_paths, None)?;
    let tracked_files = file_digests.into_keys().collect();
    Ok((hasher, tracked_files))
}

fn capture_base_key_hasher_with_digests(
    entry: &Path,
    import_paths: &[OsString],
    shared: Option<&SharedImportCache>,
) -> Result<(blake3::Hasher, PathBuf, BTreeMap<PathBuf, [u8; 32]>), Error> {
    let canonical_entry = std::fs::canonicalize(entry)?;
    let discovered = watch_imports::source_dependencies_with_digests(entry, import_paths, shared)?;
    let mut file_digests: BTreeMap<PathBuf, [u8; 32]> = BTreeMap::new();
    let mut total_bytes = 0_u64;
    for (path, (digest, len_bytes)) in discovered {
        let len_u64 = u64::try_from(len_bytes).map_err(|_| boundary("tracked source length overflow"))?;
        if len_u64 > MAX_CACHE_FILE_BYTES {
            return Err(boundary("tracked Nickel sources exceed incremental cache byte limit"));
        }
        total_bytes = total_bytes
            .checked_add(len_u64)
            .filter(|t| *t <= MAX_CACHE_TOTAL_SOURCE_BYTES)
            .ok_or_else(|| boundary("tracked Nickel sources exceed incremental cache byte limit"))?;
        let canonical_path = std::fs::canonicalize(&path)?;
        file_digests.insert(canonical_path, digest);
    }
    debug_assert!(!file_digests.is_empty(), "tracked file set must include entry file");

    let mut hasher = blake3::Hasher::new();
    hash_domain_and_stdlib(&mut hasher)?;
    hash_paths(&mut hasher, &canonical_entry, import_paths)?;
    hash_file_digests(&mut hasher, &file_digests)?;

    Ok((hasher, canonical_entry, file_digests))
}

pub(crate) fn finalize_key_for_target(mut hasher: blake3::Hasher, target: &EvalTarget) -> Result<String, Error> {
    hash_target(&mut hasher, target)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn capture_input_snapshot(
    entry: &Path,
    import_paths: &[OsString],
    target: &EvalTarget,
    shared: Option<&SharedImportCache>,
) -> Result<InputSnapshot, Error> {
    let (hasher, canonical_entry, file_digests) = capture_base_key_hasher_with_digests(entry, import_paths, shared)?;
    let cache_key = finalize_key_for_target(hasher, target)?;
    let target_index_key = compute_target_index_key(&canonical_entry, import_paths, target)?;
    let tracked_files = file_digests.keys().cloned().collect();
    Ok(InputSnapshot {
        cache_key,
        target_index_key,
        canonical_entry,
        tracked_files,
        file_digests,
    })
}

fn hash_domain_and_stdlib(hasher: &mut blake3::Hasher) -> Result<(), Error> {
    assert!(!EVAL_CACHE_SCHEMA_VERSION.is_empty(), "cache schema version must not be empty");
    assert!(!EMBEDDED_NICKEL_VERSION.is_empty(), "embedded Nickel version must not be empty");

    hash_part(hasher, EVAL_CACHE_SCHEMA_VERSION.as_bytes())?;
    hash_part(hasher, EVALUATOR_ID.as_bytes())?;
    hash_part(hasher, EVALUATOR_VERSION.as_bytes())?;
    hash_part(hasher, EMBEDDED_NICKEL_VERSION.as_bytes())?;

    let forced_tag: &[u8] = if stdlib::is_embedded_stdlib_forced() {
        b"stdlib-forced-embedded"
    } else {
        b"stdlib-auto"
    };
    hash_part(hasher, forced_tag)?;

    match stdlib::source_stdlib_dir() {
        Some(source_dir) => {
            hash_part(hasher, b"stdlib-source-dir")?;
            hash_part(hasher, source_dir.as_os_str().as_encoded_bytes())?;
        }
        None => {
            hash_part(hasher, b"stdlib-embedded-only")?;
        }
    }

    let embedded_digest = stdlib::embedded_stdlib_blake3();
    debug_assert!(crate::parse_blake3_hex(&embedded_digest).is_ok(), "embedded stdlib digest must be valid BLAKE3 hex");
    hash_part(hasher, embedded_digest.as_bytes())?;
    Ok(())
}

fn hash_paths(hasher: &mut blake3::Hasher, canonical_entry: &Path, import_paths: &[OsString]) -> Result<(), Error> {
    assert!(!canonical_entry.as_os_str().is_empty(), "canonical entry path must not be empty");
    assert!(canonical_entry.is_absolute(), "canonical entry path must be absolute");

    hash_part(hasher, b"entry-path")?;
    hash_part(hasher, canonical_entry.as_os_str().as_encoded_bytes())?;

    hash_part(hasher, b"import-paths")?;
    hash_count(hasher, import_paths.len())?;
    for raw_path in import_paths {
        let path = Path::new(raw_path);
        match std::fs::canonicalize(path) {
            Ok(canonical) => {
                hash_part(hasher, b"existing")?;
                hash_part(hasher, canonical.as_os_str().as_encoded_bytes())?;
            }
            Err(_) => {
                let normalized = normalize_path(path).map_err(Error::Io)?;
                hash_part(hasher, b"missing")?;
                hash_part(hasher, normalized.as_os_str().as_encoded_bytes())?;
            }
        }
    }
    Ok(())
}

fn hash_file_digests(hasher: &mut blake3::Hasher, digests: &BTreeMap<PathBuf, [u8; 32]>) -> Result<(), Error> {
    hash_part(hasher, b"tracked-files")?;
    hash_count(hasher, digests.len())?;
    for (path, digest) in digests {
        hash_part(hasher, path.as_os_str().as_encoded_bytes())?;
        hash_part(hasher, digest)?;
    }
    Ok(())
}

fn hash_target(hasher: &mut blake3::Hasher, target: &EvalTarget) -> Result<(), Error> {
    hash_part(hasher, b"target")?;
    match target {
        EvalTarget::FullJson => {
            hash_part(hasher, b"full-json")?;
        }
        EvalTarget::SelectedRoots { .. } => {
            let roots = target
                .canonical_selected_roots()
                .ok_or_else(|| boundary("selected roots target missing root list"))?;
            hash_part(hasher, b"selected-roots")?;
            hash_count(hasher, roots.len())?;
            for root in roots {
                hash_part(hasher, root.as_bytes())?;
            }
        }
        EvalTarget::AttrPath { segments } => {
            hash_part(hasher, b"attr-path")?;
            hash_count(hasher, segments.len())?;
            for segment in segments {
                hash_part(hasher, segment.as_bytes())?;
            }
        }
    }
    Ok(())
}

fn hash_part(hasher: &mut blake3::Hasher, bytes: &[u8]) -> Result<(), Error> {
    hash_count(hasher, bytes.len())?;
    hasher.update(bytes);
    Ok(())
}

fn hash_count(hasher: &mut blake3::Hasher, count: usize) -> Result<(), Error> {
    let count_u64 = u64::try_from(count).map_err(|_| boundary("cache key component length overflow"))?;
    hasher.update(&count_u64.to_le_bytes());
    Ok(())
}

fn boundary(message: &str) -> Error {
    Error::Boundary(message.to_string())
}

#[cfg(test)]
mod tests {
    use crunch_glue::CrunchDerivation;

    use super::*;

    fn test_stdlib_paths() -> Vec<OsString> {
        vec![stdlib::stdlib_import_path().unwrap().into_os_string()]
    }

    #[test]
    fn cold_miss_then_warm_memory_hit_tracks_transitive_imports() {
        let src_dir = tempfile::tempdir().unwrap();
        let leaf = src_dir.path().join("leaf.ncl");
        let mid = src_dir.path().join("mid.ncl");
        let main = src_dir.path().join("main.ncl");

        std::fs::write(&leaf, r#"{ value = 7 }"#).unwrap();
        std::fs::write(&mid, r#"let l = import "leaf.ncl" in { doubled = l.value * 2 }"#).unwrap();
        std::fs::write(&main, r#"let m = import "mid.ncl" in { result = m.doubled + 1 }"#).unwrap();

        let mut cache = IncrementalEvalCache::new();
        let first = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(first.status, EvalCacheStatus::Miss);
        assert_eq!(first.tracked_files.len(), 3);
        assert!(first.tracked_files.contains(&std::fs::canonicalize(&leaf).unwrap()));
        assert!(first.tracked_files.contains(&std::fs::canonicalize(&mid).unwrap()));
        assert!(first.tracked_files.contains(&std::fs::canonicalize(&main).unwrap()));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&first.json).unwrap()["result"], 15);

        let second = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(second.status, EvalCacheStatus::HitMemory);
        assert_eq!(second.json, first.json);
        assert_eq!(second.cache_key, first.cache_key);
        assert_eq!(second.tracked_files, first.tracked_files);
        assert_eq!(cache.stats(), EvalCacheStats {
            memory_hits: 1,
            disk_hits: 0,
            misses: 1,
            corrupt_disk_entries: 0,
            disk_write_errors: 0,
        });
    }

    #[test]
    fn fresh_cache_instance_hits_persistent_disk_tier() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let main = src_dir.path().join("main.ncl");
        std::fs::write(&main, r#"{ name = "disk-hit-test", count = 42 }"#).unwrap();

        let mut writer = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let cold = writer.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(cold.status, EvalCacheStatus::Miss);
        let entry_path = writer.cache_entry_path(&cold.cache_key).unwrap();
        assert!(entry_path.exists(), "cache file must be persisted at {}", entry_path.display());

        let mut reader = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let from_disk = reader.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(from_disk.status, EvalCacheStatus::HitDisk);
        assert_eq!(from_disk.json, cold.json);
        assert_eq!(from_disk.cache_key, cold.cache_key);

        let promoted = reader.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(promoted.status, EvalCacheStatus::HitMemory);
        assert_eq!(promoted.json, cold.json);
        assert_eq!(reader.stats().disk_hits, 1);
        assert_eq!(reader.stats().memory_hits, 1);
        assert_eq!(reader.stats().misses, 0);
    }

    #[test]
    fn editing_transitive_import_two_hops_deep_by_one_byte_invalidates_cache() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let leaf = src_dir.path().join("leaf.ncl");
        let mid = src_dir.path().join("mid.ncl");
        let main = src_dir.path().join("main.ncl");

        std::fs::write(&leaf, r#"{ tag = "v1" }"#).unwrap();
        std::fs::write(&mid, r#"let l = import "leaf.ncl" in { wrapped = l.tag }"#).unwrap();
        std::fs::write(&main, r#"let m = import "mid.ncl" in { out = m.wrapped }"#).unwrap();

        let mut cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let v1 = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(v1.status, EvalCacheStatus::Miss);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&v1.json).unwrap()["out"], "v1");

        let v1_warm = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(v1_warm.status, EvalCacheStatus::HitMemory);

        // Single-byte edit two hops deep: "v1" -> "v2".
        std::fs::write(&leaf, r#"{ tag = "v2" }"#).unwrap();

        let v2 = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(v2.status, EvalCacheStatus::Miss);
        assert_ne!(v2.cache_key, v1.cache_key);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&v2.json).unwrap()["out"], "v2");

        let v2_warm = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(v2_warm.status, EvalCacheStatus::HitMemory);
        assert_eq!(v2_warm.json, v2.json);
    }

    #[test]
    fn deleting_transitive_import_fails_closed_with_real_eval_error() {
        let src_dir = tempfile::tempdir().unwrap();
        let leaf = src_dir.path().join("leaf.ncl");
        let mid = src_dir.path().join("mid.ncl");
        let main = src_dir.path().join("main.ncl");

        std::fs::write(&leaf, r#"{ ok = true }"#).unwrap();
        std::fs::write(&mid, r#"import "leaf.ncl""#).unwrap();
        std::fs::write(&main, r#"import "mid.ncl""#).unwrap();

        let mut cache = IncrementalEvalCache::new();
        let initial = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(initial.status, EvalCacheStatus::Miss);

        std::fs::remove_file(&leaf).unwrap();
        let err = cache
            .eval_file_to_json(&main, &[])
            .expect_err("deleted transitive import must never return stale cached output");
        assert!(matches!(err, Error::Eval(_)), "expected real Nickel eval error, got: {err}");
    }

    #[test]
    fn corrupt_and_truncated_disk_cache_entries_fail_closed_and_self_heal() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let main = src_dir.path().join("main.ncl");
        std::fs::write(&main, r#"{ status = "healthy", n = 99 }"#).unwrap();

        let mut initial = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let expected = initial.eval_file_to_json(&main, &[]).unwrap();
        let cache_file = initial.cache_entry_path(&expected.cache_key).unwrap();

        // Case 1: Truncated JSON file.
        std::fs::write(&cache_file, b"{\"schema_version\":\"mantle").unwrap();
        let mut after_truncate = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let healed = after_truncate.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(healed.status, EvalCacheStatus::Miss);
        assert_eq!(healed.json, expected.json);
        assert_eq!(after_truncate.stats().corrupt_disk_entries, 1);

        // Verify self-healing: a fresh instance now gets HitDisk!
        let mut verified = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let disk_hit = verified.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(disk_hit.status, EvalCacheStatus::HitDisk);
        assert_eq!(disk_hit.json, expected.json);

        // Case 2: Valid JSON with tampered payload (BLAKE3 mismatch).
        let mut tampered: serde_json::Value = serde_json::from_slice(&std::fs::read(&cache_file).unwrap()).unwrap();
        tampered["json"] = serde_json::Value::String(r#"{"status":"poisoned","n":0}"#.to_string());
        std::fs::write(&cache_file, serde_json::to_vec(&tampered).unwrap()).unwrap();

        let mut after_tamper = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let healed_tamper = after_tamper.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(healed_tamper.status, EvalCacheStatus::Miss);
        assert_eq!(healed_tamper.json, expected.json);
        assert_eq!(after_tamper.stats().corrupt_disk_entries, 1);

        // Case 3: Unknown field rejected by #[serde(deny_unknown_fields)].
        let mut unknown_field: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cache_file).unwrap()).unwrap();
        unknown_field["unexpected_extra"] = serde_json::Value::Bool(true);
        std::fs::write(&cache_file, serde_json::to_vec(&unknown_field).unwrap()).unwrap();

        let mut after_unknown = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let healed_unknown = after_unknown.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(healed_unknown.status, EvalCacheStatus::Miss);
        assert_eq!(healed_unknown.json, expected.json);
        assert_eq!(after_unknown.stats().corrupt_disk_entries, 1);

        // Final verification that self-healing restored a valid disk entry.
        let mut final_reader = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let final_hit = final_reader.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(final_hit.status, EvalCacheStatus::HitDisk);
        assert_eq!(final_hit.json, expected.json);
    }

    #[test]
    fn selected_roots_target_is_canonical_lazy_and_isolated_from_full_json() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let main = src_dir.path().join("roots.ncl");
        std::fs::write(
            &main,
            r#"{
              alpha = { name = "alpha", count = 1 },
              beta = { name = "beta", count = 2 },
              broken = std.fail_with "unselected root must stay lazy",
            }"#,
        )
        .unwrap();

        let mut cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let first = cache.eval_file_selected_roots(&main, &[], &["beta".to_string(), "alpha".to_string()]).unwrap();
        assert_eq!(first.status, EvalCacheStatus::Miss);
        let parsed: serde_json::Value = serde_json::from_str(&first.json).unwrap();
        assert_eq!(parsed["alpha"]["count"], 1);
        assert_eq!(parsed["beta"]["count"], 2);
        assert!(parsed.get("broken").is_none());

        // Different input ordering with duplicate root canonicalizes to the exact same cache key.
        let second = cache
            .eval_file_selected_roots(&main, &[], &["alpha".to_string(), "beta".to_string(), "alpha".to_string()])
            .unwrap();
        assert_eq!(second.status, EvalCacheStatus::HitMemory);
        assert_eq!(second.cache_key, first.cache_key);
        assert_eq!(second.json, first.json);

        // Different root selection uses a distinct cache key.
        let alpha_only = cache.eval_file_selected_roots(&main, &[], &["alpha".to_string()]).unwrap();
        assert_eq!(alpha_only.status, EvalCacheStatus::Miss);
        assert_ne!(alpha_only.cache_key, first.cache_key);
        let alpha_parsed: serde_json::Value = serde_json::from_str(&alpha_only.json).unwrap();
        assert!(alpha_parsed.get("alpha").is_some());
        assert!(alpha_parsed.get("beta").is_none());
    }

    #[test]
    fn memory_tier_enforces_max_entries_bound() {
        let src_dir = tempfile::tempdir().unwrap();
        let f1 = src_dir.path().join("a.ncl");
        let f2 = src_dir.path().join("b.ncl");
        let f3 = src_dir.path().join("c.ncl");
        std::fs::write(&f1, "{ v = 1 }").unwrap();
        std::fs::write(&f2, "{ v = 2 }").unwrap();
        std::fs::write(&f3, "{ v = 3 }").unwrap();

        let mut cache = IncrementalEvalCache::new().with_max_memory_entries(2);
        assert_eq!(cache.eval_file_to_json(&f1, &[]).unwrap().status, EvalCacheStatus::Miss);
        assert_eq!(cache.eval_file_to_json(&f2, &[]).unwrap().status, EvalCacheStatus::Miss);
        assert_eq!(cache.memory_len(), 2);

        assert_eq!(cache.eval_file_to_json(&f3, &[]).unwrap().status, EvalCacheStatus::Miss);
        assert_eq!(cache.memory_len(), 2);
        // f1 was evicted as oldest entry; f2 and f3 remain hot.
        assert_eq!(cache.eval_file_to_json(&f2, &[]).unwrap().status, EvalCacheStatus::HitMemory);
        assert_eq!(cache.eval_file_to_json(&f3, &[]).unwrap().status, EvalCacheStatus::HitMemory);
        assert_eq!(cache.eval_file_to_json(&f1, &[]).unwrap().status, EvalCacheStatus::Miss);
    }

    #[test]
    fn nickel_118_symbolic_example_roundtrips_through_incremental_eval_cache_and_converts_identically() {
        let paths = test_stdlib_paths();
        let disk_dir = tempfile::tempdir().unwrap();
        let example_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/nickel-118-symbolic.ncl");
        assert!(example_path.exists(), "showcase example must exist at {}", example_path.display());

        // Reference uncached evaluation (`evaluate` -> `to_serde`) + `crunch_glue::convert`.
        let uncached_expr = evaluate(&example_path, &paths).unwrap();
        let uncached_drv: CrunchDerivation = uncached_expr.to_serde().unwrap();
        let mut uncached_conv_cache = crunch_glue::ConversionCache::default();
        let (uncached_drv_path, uncached_nix_drv) =
            crunch_glue::convert(&uncached_drv, &mut uncached_conv_cache).unwrap();

        // 1. Cold evaluation -> Miss.
        let mut cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let miss = cache.eval_file_to_json(&example_path, &paths).unwrap();
        assert_eq!(miss.status, EvalCacheStatus::Miss);
        assert!(
            miss.tracked_files.len() >= 3,
            "must track entry file plus transitive stdlib imports, got {:?}",
            miss.tracked_files
        );

        // 2. Warm in-memory repeat -> HitMemory (byte-identical JSON).
        let mem_hit = cache.eval_file_to_json(&example_path, &paths).unwrap();
        assert_eq!(mem_hit.status, EvalCacheStatus::HitMemory);
        assert_eq!(mem_hit.json, miss.json);
        assert_eq!(mem_hit.cache_key, miss.cache_key);

        // 3. Fresh cache instance pointing at same disk dir -> HitDisk (byte-identical JSON).
        let mut fresh_cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let (cached_drv, disk_hit) =
            fresh_cache.eval_file_and_deserialize::<CrunchDerivation>(&example_path, &paths).unwrap();
        assert_eq!(disk_hit.status, EvalCacheStatus::HitDisk);
        assert_eq!(disk_hit.json, miss.json);
        assert_eq!(disk_hit.cache_key, miss.cache_key);

        // 4. Prove cached JSON converts identically through crunch_glue::convert.
        let mut cached_conv_cache = crunch_glue::ConversionCache::default();
        let (cached_drv_path, cached_nix_drv) = crunch_glue::convert(&cached_drv, &mut cached_conv_cache).unwrap();
        assert_eq!(cached_drv.name, "nickel-118-demo-2.0");
        assert_eq!(cached_drv_path, uncached_drv_path);
        assert_eq!(cached_nix_drv, uncached_nix_drv);
        assert_eq!(cached_nix_drv.input_derivations.len(), 3);
    }

    #[test]
    fn evaluate_attr_to_canonical_json_projects_lazily_and_rejects_empty_segments() {
        let src_dir = tempfile::tempdir().unwrap();
        let main = src_dir.path().join("attrs.ncl");
        std::fs::write(
            &main,
            r#"{
              nested = { answer = 42, label = "ok" },
              broken = std.fail_with "unselected field must remain lazy",
            }"#,
        )
        .unwrap();

        let answer =
            evaluate_attr_to_canonical_json(&main, &[], &["nested".to_string(), "answer".to_string()]).unwrap();
        assert_eq!(answer, "42");

        let nested = evaluate_attr_to_canonical_json(&main, &[], &["nested".to_string()]).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&nested).unwrap();
        assert_eq!(parsed, serde_json::json!({ "answer": 42, "label": "ok" }));

        assert!(evaluate_attr_to_canonical_json(&main, &[], &[]).is_err());
        assert!(evaluate_attr_to_canonical_json(&main, &[], &[String::new()]).is_err());
    }

    #[test]
    fn dep_graph_index_persists_hits_fast_across_fresh_instances_and_invalidates_leaf() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let leaf = src_dir.path().join("leaf.ncl");
        let mid = src_dir.path().join("mid.ncl");
        let main = src_dir.path().join("main.ncl");

        std::fs::write(&leaf, "{ factor = 7, items = std.array.generate (fun i => i * i) 64 }\n").unwrap();
        std::fs::write(
            &mid,
            "let l = import \"leaf.ncl\" in { sum = std.array.fold_left (+) 0 l.items, factor = l.factor }\n",
        )
        .unwrap();
        std::fs::write(&main, "let m = import \"mid.ncl\" in { total = m.sum * m.factor }\n").unwrap();

        // 1. Cold eval populates BOTH content entry and depgraph index.
        let mut writer = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let cold_start = std::time::Instant::now();
        let cold = writer.eval_file_to_json(&main, &[]).unwrap();
        let cold_elapsed = cold_start.elapsed();
        assert_eq!(cold.status, EvalCacheStatus::Miss);
        let idx_path = writer.dep_graph_index_path(&main, &[], &EvalTarget::FullJson).unwrap();
        assert!(idx_path.exists(), "depgraph index must persist at {}", idx_path.display());

        // 2. Fresh instance hits L2 dep-graph index directly (zero TermParser, zero Nickel eval).
        let mut reader = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let warm_start = std::time::Instant::now();
        let warm = reader.eval_file_to_json(&main, &[]).unwrap();
        let warm_elapsed = warm_start.elapsed();
        assert_eq!(warm.status, EvalCacheStatus::HitDisk);
        assert_eq!(warm.json, cold.json);
        assert_eq!(warm.cache_key, cold.cache_key);
        assert_eq!(warm.tracked_files, cold.tracked_files);
        eprintln!(
            "eval_cache depgraph benchmark: cold={}us warm_disk={}us",
            cold_elapsed.as_micros(),
            warm_elapsed.as_micros()
        );

        // 3. Corrupt depgraph index file -> fails closed and heals cleanly.
        std::fs::write(&idx_path, b"{corrupt-depgraph").unwrap();
        let mut healer = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let healed = healer.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(healed.json, cold.json);
        assert_eq!(healer.stats().corrupt_disk_entries, 1);

        // 4. Single-byte edit to leaf.ncl invalidates immediately on a fresh instance.
        std::fs::write(&leaf, "{ factor = 8, items = std.array.generate (fun i => i * i) 64 }\n").unwrap();
        let mut after_edit = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let miss = after_edit.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(miss.status, EvalCacheStatus::Miss);
        assert_ne!(miss.json, cold.json);
        assert_ne!(miss.cache_key, cold.cache_key);
    }

    #[test]
    fn parallel_batch_eval_matches_sequential_and_deduplicates_shared_imports() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let shared = src_dir.path().join("shared_catalog.ncl");
        std::fs::write(&shared, "{ base = 100, scale = 3, table = std.array.generate (fun i => i + 1) 16 }\n").unwrap();

        let mut targets = Vec::new();
        for idx in 0..8_usize {
            let p = src_dir.path().join(format!("suite_{idx:02}.ncl"));
            std::fs::write(
                &p,
                format!(
                    "let c = import \"shared_catalog.ncl\" in {{ id = {idx}, score = c.base + {idx} * c.scale, nested = {{ v = {idx} * 10 }} }}\n"
                ),
            )
            .unwrap();
            if idx % 2 == 0 {
                targets.push(BatchEvalTarget::full_json(&p));
            } else {
                targets.push(BatchEvalTarget::attr_path(&p, ["nested", "v"]));
            }
        }

        // Sequential baseline.
        let mut seq_cache = IncrementalEvalCache::new();
        let seq_results: Vec<CachedEvalResult> =
            targets.iter().map(|t| seq_cache.eval_file_with_target(&t.entry, &[], &t.target).unwrap()).collect();

        // Parallel batch cold eval.
        let mut par_cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let (par_cold, cold_import_stats) = par_cache.eval_batch_parallel_with_stats(&targets, &[], Some(4)).unwrap();
        assert_eq!(par_cold.len(), seq_results.len());
        for (idx, (par, seq)) in par_cold.iter().zip(&seq_results).enumerate() {
            assert_eq!(par.status, EvalCacheStatus::Miss);
            assert_eq!(par.json, seq.json, "parallel batch JSON mismatch at index {idx}");
            assert_eq!(par.cache_key, seq.cache_key, "parallel batch cache_key mismatch at index {idx}");
        }
        assert!(
            cold_import_stats.cache_hits >= 1,
            "shared_catalog.ncl must be reused across parallel batch workers, got {cold_import_stats:?}"
        );

        // Fresh instance parallel batch hits L2 disk dep-graph cache for every target!
        let mut fresh_cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let (par_warm, _warm_stats) = fresh_cache.eval_batch_parallel_with_stats(&targets, &[], Some(4)).unwrap();
        for (idx, (warm, seq)) in par_warm.iter().zip(&seq_results).enumerate() {
            assert_eq!(warm.status, EvalCacheStatus::HitDisk, "expected L2 disk hit at index {idx}");
            assert_eq!(warm.json, seq.json);
            assert_eq!(warm.cache_key, seq.cache_key);
        }
        assert_eq!(fresh_cache.stats().disk_hits, targets.len() as u64);
        assert_eq!(fresh_cache.stats().misses, 0);
    }

    #[test]
    fn disk_cache_enforces_max_disk_entries_bound() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let mut cache = IncrementalEvalCache::with_disk_dir(disk_dir.path()).with_max_disk_entries(4);

        for idx in 0..6_usize {
            let p = src_dir.path().join(format!("m_{idx}.ncl"));
            std::fs::write(&p, format!("{{ idx = {idx} }}\n")).unwrap();
            let res = cache.eval_file_to_json(&p, &[]).unwrap();
            assert_eq!(res.status, EvalCacheStatus::Miss);
        }
        let json_files = std::fs::read_dir(disk_dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".json")))
            .count();
        assert!(json_files <= 4, "disk cache must prune excess entries, found {json_files}");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_disk_cache_dir_fails_closed() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        let link_dir = dir.path().join("link");
        std::fs::create_dir_all(&real_dir).unwrap();
        symlink(&real_dir, &link_dir).unwrap();

        let entry = dir.path().join("entry.ncl");
        std::fs::write(&entry, "{ ok = true }\n").unwrap();

        let mut cache = IncrementalEvalCache::with_disk_dir(&link_dir);
        let res = cache.eval_file_to_json(&entry, &[]).unwrap();
        assert_eq!(res.status, EvalCacheStatus::Miss);
        assert_eq!(res.json, r#"{"ok":true}"#);
        assert!(cache.stats().disk_write_errors >= 1, "symlink cache dir must refuse disk writes");
    }
}
