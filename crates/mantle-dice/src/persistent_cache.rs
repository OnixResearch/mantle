//! Persistent disk-backed BLAKE3 dependency-graph cache for [`crate::DiceEngine`]
//! and `mantle` incremental evaluation daemons / CLI invocations.
//!
//! Each snapshot atomically persists `(entry_file, attr, target_key, transitive
//! imported file BLAKE3 digests) -> (value_blake3, payload)` so cold-process
//! CLI runs and restarted daemons hit L2 cache in milliseconds when no
//! transitive dependency changed, while failing closed on any edit, deletion,
//! symlink traversal, size-bound violation, or corrupt cache file.

use std::collections::BTreeMap;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde::Serialize;

use crate::engine::DiceError;
use crate::engine::hash_bytes;
use crate::engine::is_valid_hash;
use crate::file_tracker::SharedFileDigestCache;
use crate::file_tracker::hash_regular_file;
use crate::file_tracker::reject_symlink_path;

/// Schema identifier stamped into every persisted dependency-graph snapshot.
pub const DEP_GRAPH_CACHE_SCHEMA_V1: &str = "mantle.dice-dep-graph.v1";

/// Default maximum number of `.depgraph.json` files retained in one cache directory.
pub const DEFAULT_MAX_DISK_ENTRIES: usize = 1_024;

/// Default maximum cumulative bytes retained across all `.depgraph.json` files (128 MiB).
pub const DEFAULT_MAX_DISK_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

/// Default maximum serialized byte size for one `.depgraph.json` file (32 MiB).
pub const DEFAULT_MAX_DISK_ENTRY_BYTES: u64 = 32 * 1024 * 1024;

/// Default maximum transitive file dependencies permitted in one snapshot.
pub const DEFAULT_MAX_DEP_FILES: usize = 2_048;

/// Default maximum byte size read from one tracked source file during verification (16 MiB).
pub const DEFAULT_MAX_DEP_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Default maximum cumulative source bytes verified for one snapshot (128 MiB).
pub const DEFAULT_MAX_DEP_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

const DEP_GRAPH_INDEX_DOMAIN: &[u8] = b"mantle.dice-dep-graph-index.v1\0";
const DEP_GRAPH_DEPS_DOMAIN: &[u8] = b"mantle.dice-dep-graph-deps.v1\0";
const SNAPSHOT_PREFIX: &str = "dg-";
const SNAPSHOT_SUFFIX: &str = ".depgraph.json";
static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

/// Fail-closed resource and security bounds for [`PersistentDepGraphCache`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepGraphCacheConfig {
    /// Maximum `.depgraph.json` files retained on disk before pruning oldest entries.
    pub max_entries: usize,
    /// Maximum total bytes across all `.depgraph.json` files before pruning oldest entries.
    pub max_total_bytes: u64,
    /// Maximum serialized bytes allowed for a single `.depgraph.json` snapshot.
    pub max_entry_bytes: u64,
    /// Maximum number of transitive file dependencies tracked in one snapshot.
    pub max_dep_files: usize,
    /// Maximum byte size accepted for any single dependency file during verification.
    pub max_dep_file_bytes: u64,
    /// Maximum cumulative dependency bytes verified for one lookup.
    pub max_dep_total_bytes: u64,
    /// Reject symlinked dependency source paths during lookup verification.
    pub reject_symlink_sources: bool,
}

impl Default for DepGraphCacheConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_DISK_ENTRIES,
            max_total_bytes: DEFAULT_MAX_DISK_TOTAL_BYTES,
            max_entry_bytes: DEFAULT_MAX_DISK_ENTRY_BYTES,
            max_dep_files: DEFAULT_MAX_DEP_FILES,
            max_dep_file_bytes: DEFAULT_MAX_DEP_FILE_BYTES,
            max_dep_total_bytes: DEFAULT_MAX_DEP_TOTAL_BYTES,
            reject_symlink_sources: true,
        }
    }
}

impl DepGraphCacheConfig {
    /// Validate that all capacity bounds are strictly positive and consistent.
    pub fn validate(&self) -> Result<(), DiceError> {
        if self.max_entries == 0 {
            return Err(DiceError::EvalFailed("dep-graph cache max_entries must be >= 1".into()));
        }
        if self.max_total_bytes == 0 {
            return Err(DiceError::EvalFailed("dep-graph cache max_total_bytes must be >= 1".into()));
        }
        if self.max_entry_bytes == 0 {
            return Err(DiceError::EvalFailed("dep-graph cache max_entry_bytes must be >= 1".into()));
        }
        if self.max_dep_files == 0 {
            return Err(DiceError::EvalFailed("dep-graph cache max_dep_files must be >= 1".into()));
        }
        if self.max_dep_file_bytes == 0 {
            return Err(DiceError::EvalFailed("dep-graph cache max_dep_file_bytes must be >= 1".into()));
        }
        if self.max_dep_total_bytes == 0 {
            return Err(DiceError::EvalFailed("dep-graph cache max_dep_total_bytes must be >= 1".into()));
        }
        Ok(())
    }
}

/// Telemetry counters for [`PersistentDepGraphCache`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepGraphCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub invalidated: u64,
    pub corrupt_entries: u64,
    pub stores: u64,
    pub pruned_entries: u64,
    pub rejected_symlinks: u64,
}

/// Verified L2 cache hit returned only after every recorded transitive dependency
/// and payload BLAKE3 digest matched on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDepGraphHit {
    pub target_key: String,
    pub entry_file: PathBuf,
    pub attr: Option<String>,
    pub deps: BTreeMap<PathBuf, String>,
    pub deps_blake3: String,
    pub value_blake3: String,
    pub payload: Vec<u8>,
}

/// Outcome of probing [`PersistentDepGraphCache::lookup_verified`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepGraphLookup {
    /// Snapshot verified and every transitive file dependency matched byte-for-byte.
    Hit(VerifiedDepGraphHit),
    /// No snapshot exists on disk for this target key.
    Miss,
    /// Snapshot existed, but at least one tracked dependency changed, vanished, or exceeded bounds.
    Invalidated { changed_files: Vec<PathBuf> },
    /// Snapshot file was corrupt, truncated, tampered, oversized, or symlinked (fail-closed).
    Corrupt { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "encoding", content = "data", rename_all = "snake_case", deny_unknown_fields)]
enum StoredPayload {
    Utf8(String),
    Hex(String),
}

impl StoredPayload {
    fn from_bytes(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(text) => Self::Utf8(text),
            Err(err) => {
                let raw = err.into_bytes();
                let mut hex = String::with_capacity(raw.len() * 2);
                for b in raw {
                    hex.push_str(&format!("{b:02x}"));
                }
                Self::Hex(hex)
            }
        }
    }

    fn into_bytes(self) -> Result<Vec<u8>, String> {
        match self {
            Self::Utf8(text) => Ok(text.into_bytes()),
            Self::Hex(hex) => {
                if !hex.len().is_multiple_of(2) || !hex.is_ascii() {
                    return Err("malformed hex payload".into());
                }
                let mut out = Vec::with_capacity(hex.len() / 2);
                for i in (0..hex.len()).step_by(2) {
                    let byte = u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| "invalid hex byte".to_string())?;
                    out.push(byte);
                }
                Ok(out)
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskDepGraphRecord {
    schema: String,
    target_key: String,
    entry_file: PathBuf,
    attr: Option<String>,
    deps: BTreeMap<PathBuf, String>,
    deps_blake3: String,
    value_blake3: String,
    payload: StoredPayload,
}

#[derive(Default)]
struct CacheCounters {
    hits: AtomicU64,
    misses: AtomicU64,
    invalidated: AtomicU64,
    corrupt_entries: AtomicU64,
    stores: AtomicU64,
    pruned_entries: AtomicU64,
    rejected_symlinks: AtomicU64,
}

/// Atomic, fail-closed, disk-backed BLAKE3 dependency-graph cache.
#[derive(Clone)]
pub struct PersistentDepGraphCache {
    dir: PathBuf,
    config: DepGraphCacheConfig,
    counters: Arc<CacheCounters>,
}

impl PersistentDepGraphCache {
    /// Open (or create) a persistent dependency-graph cache directory, rejecting symlink dirs
    /// fail-closed.
    pub fn open(dir: impl Into<PathBuf>, config: DepGraphCacheConfig) -> Result<Self, DiceError> {
        config.validate()?;
        let dir = dir.into();
        if dir.as_os_str().is_empty() {
            return Err(DiceError::EvalFailed("dep-graph cache directory must not be empty".into()));
        }
        validate_or_create_cache_dir(&dir)?;
        Ok(Self {
            dir,
            config,
            counters: Arc::new(CacheCounters::default()),
        })
    }

    /// Return the configured cache directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Return the active cache configuration.
    pub fn config(&self) -> &DepGraphCacheConfig {
        &self.config
    }

    /// Return cumulative cache counters.
    pub fn stats(&self) -> DepGraphCacheStats {
        DepGraphCacheStats {
            hits: self.counters.hits.load(Ordering::Relaxed),
            misses: self.counters.misses.load(Ordering::Relaxed),
            invalidated: self.counters.invalidated.load(Ordering::Relaxed),
            corrupt_entries: self.counters.corrupt_entries.load(Ordering::Relaxed),
            stores: self.counters.stores.load(Ordering::Relaxed),
            pruned_entries: self.counters.pruned_entries.load(Ordering::Relaxed),
            rejected_symlinks: self.counters.rejected_symlinks.load(Ordering::Relaxed),
        }
    }

    /// Deterministic on-disk snapshot file path for `target_key`.
    pub fn entry_path_for_target(&self, target_key: &str) -> PathBuf {
        let index_hex = index_hash_for_target(target_key);
        self.dir.join(format!("{SNAPSHOT_PREFIX}{index_hex}{SNAPSHOT_SUFFIX}"))
    }

    /// Probe the on-disk snapshot for `target_key` and verify BOTH snapshot integrity
    /// AND every transitive dependency's live BLAKE3 content digest on disk.
    pub fn lookup_verified(&self, target_key: &str, shared_digests: Option<&SharedFileDigestCache>) -> DepGraphLookup {
        if target_key.is_empty() {
            self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
            return DepGraphLookup::Corrupt {
                reason: "empty target key".into(),
            };
        }
        if let Err(reason) = ensure_plain_directory(&self.dir) {
            if reason.contains("symlink") {
                self.counters.rejected_symlinks.fetch_add(1, Ordering::Relaxed);
            }
            self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
            return DepGraphLookup::Corrupt { reason };
        }

        let path = self.entry_path_for_target(target_key);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.counters.misses.fetch_add(1, Ordering::Relaxed);
                return DepGraphLookup::Miss;
            }
            Err(err) => {
                self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
                return DepGraphLookup::Corrupt {
                    reason: format!("stat cache entry: {err}"),
                };
            }
        };

        if meta.file_type().is_symlink() {
            self.counters.rejected_symlinks.fetch_add(1, Ordering::Relaxed);
            self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
            return DepGraphLookup::Corrupt {
                reason: "cache entry file is a symlink".into(),
            };
        }
        if !meta.file_type().is_file() {
            self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
            return DepGraphLookup::Corrupt {
                reason: "cache entry path is not a regular file".into(),
            };
        }

        let file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.counters.misses.fetch_add(1, Ordering::Relaxed);
                return DepGraphLookup::Miss;
            }
            Err(err) => {
                self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
                return DepGraphLookup::Corrupt {
                    reason: format!("open cache entry: {err}"),
                };
            }
        };

        let mut bytes = Vec::new();
        if let Err(err) = file.take(self.config.max_entry_bytes.saturating_add(1)).read_to_end(&mut bytes) {
            self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
            return DepGraphLookup::Corrupt {
                reason: format!("read cache entry: {err}"),
            };
        }
        let Ok(read_len) = u64::try_from(bytes.len()) else {
            self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
            return DepGraphLookup::Corrupt {
                reason: "cache entry length overflow".into(),
            };
        };
        if read_len == 0 || read_len > self.config.max_entry_bytes {
            self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
            return DepGraphLookup::Corrupt {
                reason: format!("cache entry size {read_len} outside 1..={}", self.config.max_entry_bytes),
            };
        }

        let record: DiskDepGraphRecord = match serde_json::from_slice(&bytes) {
            Ok(rec) => rec,
            Err(err) => {
                self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
                return DepGraphLookup::Corrupt {
                    reason: format!("decode cache entry JSON: {err}"),
                };
            }
        };

        if let Err(reason) = self.validate_record(&record, target_key) {
            self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
            return DepGraphLookup::Corrupt { reason };
        }

        let payload = match record.payload.into_bytes() {
            Ok(bytes) => bytes,
            Err(reason) => {
                self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
                return DepGraphLookup::Corrupt { reason };
            }
        };
        if hash_bytes(&payload) != record.value_blake3 {
            self.counters.corrupt_entries.fetch_add(1, Ordering::Relaxed);
            return DepGraphLookup::Corrupt {
                reason: "payload BLAKE3 integrity mismatch".into(),
            };
        }

        // Verify EVERY recorded transitive file dependency on disk.
        let mut changed_files = Vec::new();
        let mut remaining_bytes = self.config.max_dep_total_bytes;

        for (dep_path, expected_hash) in &record.deps {
            if self.config.reject_symlink_sources && reject_symlink_path(dep_path).is_err() {
                self.counters.rejected_symlinks.fetch_add(1, Ordering::Relaxed);
                changed_files.push(dep_path.clone());
                continue;
            }
            let digest_result = match shared_digests {
                Some(shared) => shared.digest_file(dep_path),
                None => {
                    let limit = remaining_bytes.min(self.config.max_dep_file_bytes);
                    hash_regular_file(dep_path, limit, self.config.reject_symlink_sources)
                }
            };
            match digest_result {
                Ok(current) => {
                    if current.len_bytes > remaining_bytes {
                        changed_files.push(dep_path.clone());
                        continue;
                    }
                    remaining_bytes = remaining_bytes.saturating_sub(current.len_bytes);
                    if current.blake3 != *expected_hash {
                        changed_files.push(dep_path.clone());
                    }
                }
                Err(_) => {
                    changed_files.push(dep_path.clone());
                }
            }
        }

        if !changed_files.is_empty() {
            self.counters.invalidated.fetch_add(1, Ordering::Relaxed);
            return DepGraphLookup::Invalidated { changed_files };
        }

        self.counters.hits.fetch_add(1, Ordering::Relaxed);
        DepGraphLookup::Hit(VerifiedDepGraphHit {
            target_key: record.target_key,
            entry_file: record.entry_file,
            attr: record.attr,
            deps: record.deps,
            deps_blake3: record.deps_blake3,
            value_blake3: record.value_blake3,
            payload,
        })
    }

    /// Atomically persist a verified dependency-graph snapshot and prune excess disk entries.
    pub fn store(
        &self,
        entry_file: &Path,
        attr: Option<&str>,
        target_key: &str,
        deps: BTreeMap<PathBuf, String>,
        payload: Vec<u8>,
    ) -> Result<VerifiedDepGraphHit, DiceError> {
        if target_key.is_empty() {
            return Err(DiceError::EvalFailed("target_key must not be empty".into()));
        }
        if entry_file.as_os_str().is_empty() {
            return Err(DiceError::EvalFailed("entry_file must not be empty".into()));
        }
        if deps.is_empty() {
            return Err(DiceError::EvalFailed("dep-graph snapshot must record at least one file dependency".into()));
        }
        if deps.len() > self.config.max_dep_files {
            return Err(DiceError::EvalFailed(format!(
                "dep-graph snapshot dependency count {} exceeds ceiling {}",
                deps.len(),
                self.config.max_dep_files
            )));
        }
        for (dep_path, digest) in &deps {
            if dep_path.as_os_str().is_empty() {
                return Err(DiceError::EvalFailed("dependency path must not be empty".into()));
            }
            if !is_valid_hash(digest) {
                return Err(DiceError::EvalFailed(format!(
                    "invalid BLAKE3 digest for {}: {digest}",
                    dep_path.display()
                )));
            }
        }

        validate_or_create_cache_dir(&self.dir)?;
        let final_path = self.entry_path_for_target(target_key);
        if let Ok(meta) = std::fs::symlink_metadata(&final_path)
            && meta.file_type().is_symlink()
        {
            self.counters.rejected_symlinks.fetch_add(1, Ordering::Relaxed);
            return Err(DiceError::EvalFailed(format!(
                "refusing to overwrite symlink cache file {}",
                final_path.display()
            )));
        }

        let attr_owned = attr.map(ToString::to_string);
        let deps_blake3 = compute_deps_blake3(entry_file, attr, target_key, &deps)?;
        let value_blake3 = hash_bytes(&payload);

        let record = DiskDepGraphRecord {
            schema: DEP_GRAPH_CACHE_SCHEMA_V1.to_string(),
            target_key: target_key.to_string(),
            entry_file: entry_file.to_path_buf(),
            attr: attr_owned.clone(),
            deps: deps.clone(),
            deps_blake3: deps_blake3.clone(),
            value_blake3: value_blake3.clone(),
            payload: StoredPayload::from_bytes(payload.clone()),
        };

        let serialized = serde_json::to_vec(&record)
            .map_err(|e| DiceError::EvalFailed(format!("serialize dep-graph snapshot: {e}")))?;
        let serialized_len =
            u64::try_from(serialized.len()).map_err(|_| DiceError::EvalFailed("snapshot size overflow".into()))?;
        if serialized_len > self.config.max_entry_bytes {
            return Err(DiceError::EvalFailed(format!(
                "dep-graph snapshot size {serialized_len} exceeds max_entry_bytes {}",
                self.config.max_entry_bytes
            )));
        }

        let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let index_hex = index_hash_for_target(target_key);
        let tmp_path = self.dir.join(format!(".tmp-dg-{}-{}-{nonce}.json", &index_hex[..16], std::process::id()));

        let write_result = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp_path)?;
            file.write_all(&serialized)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp_path, &final_path)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(DiceError::Io(format!("persist dep-graph snapshot {}: {err}", final_path.display())));
        }

        self.counters.stores.fetch_add(1, Ordering::Relaxed);
        let _ = self.prune_excess_entries(&final_path);

        Ok(VerifiedDepGraphHit {
            target_key: target_key.to_string(),
            entry_file: entry_file.to_path_buf(),
            attr: attr_owned,
            deps,
            deps_blake3,
            value_blake3,
            payload,
        })
    }

    fn validate_record(&self, record: &DiskDepGraphRecord, expected_target_key: &str) -> Result<(), String> {
        if record.schema != DEP_GRAPH_CACHE_SCHEMA_V1 {
            return Err(format!("schema mismatch: {}", record.schema));
        }
        if record.target_key != expected_target_key {
            return Err("target_key mismatch".into());
        }
        if record.entry_file.as_os_str().is_empty() {
            return Err("empty entry_file".into());
        }
        if record.deps.is_empty() || record.deps.len() > self.config.max_dep_files {
            return Err(format!("invalid dep count: {}", record.deps.len()));
        }
        if !is_valid_hash(&record.deps_blake3) || !is_valid_hash(&record.value_blake3) {
            return Err("malformed BLAKE3 hash in snapshot header".into());
        }
        for (path, digest) in &record.deps {
            if path.as_os_str().is_empty() || !is_valid_hash(digest) {
                return Err(format!("malformed dependency entry for {}", path.display()));
            }
        }
        let recomputed_deps =
            compute_deps_blake3(&record.entry_file, record.attr.as_deref(), &record.target_key, &record.deps)
                .map_err(|e| e.to_string())?;
        if recomputed_deps != record.deps_blake3 {
            return Err("deps_blake3 integrity mismatch".into());
        }
        Ok(())
    }

    fn prune_excess_entries(&self, keep_path: &Path) -> std::io::Result<()> {
        let mut entries: Vec<(u128, String, PathBuf, u64)> = Vec::new();
        let mut total_bytes = 0_u64;

        for entry in std::fs::read_dir(&self.dir)? {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with(SNAPSHOT_PREFIX) || !name.ends_with(SNAPSHOT_SUFFIX) {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            let len = meta.len();
            let mtime =
                meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
            total_bytes = total_bytes.saturating_add(len);
            entries.push((mtime, name.to_string(), path, len));
        }

        if entries.len() <= self.config.max_entries && total_bytes <= self.config.max_total_bytes {
            return Ok(());
        }

        // Oldest mtime first, tie-broken deterministically by filename.
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut remaining_count = entries.len();
        for (_, _, path, len) in entries {
            if remaining_count <= self.config.max_entries && total_bytes <= self.config.max_total_bytes {
                break;
            }
            if path == keep_path {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                remaining_count = remaining_count.saturating_sub(1);
                total_bytes = total_bytes.saturating_sub(len);
                self.counters.pruned_entries.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

fn validate_or_create_cache_dir(dir: &Path) -> Result<(), DiceError> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(DiceError::EvalFailed(format!(
                    "dep-graph cache directory must not be a symlink: {}",
                    dir.display()
                )));
            }
            if !meta.file_type().is_dir() {
                return Err(DiceError::EvalFailed(format!(
                    "dep-graph cache path is not a directory: {}",
                    dir.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir)
                .map_err(|e| DiceError::Io(format!("create cache dir {}: {e}", dir.display())))?;
            ensure_plain_directory(dir).map_err(DiceError::EvalFailed)
        }
        Err(err) => Err(DiceError::Io(format!("stat cache dir {}: {err}", dir.display()))),
    }
}

fn ensure_plain_directory(dir: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(dir).map_err(|e| format!("stat cache dir: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!("cache directory is a symlink: {}", dir.display()));
    }
    if !meta.file_type().is_dir() {
        return Err(format!("cache path is not a directory: {}", dir.display()));
    }
    Ok(())
}

fn index_hash_for_target(target_key: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(DEP_GRAPH_INDEX_DOMAIN);
    let len = u64::try_from(target_key.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(target_key.as_bytes());
    hasher.finalize().to_hex().to_string()
}

fn compute_deps_blake3(
    entry_file: &Path,
    attr: Option<&str>,
    target_key: &str,
    deps: &BTreeMap<PathBuf, String>,
) -> Result<String, DiceError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(DEP_GRAPH_DEPS_DOMAIN);
    hash_part(&mut hasher, target_key.as_bytes())?;
    hash_part(&mut hasher, entry_file.as_os_str().as_encoded_bytes())?;
    match attr {
        Some(a) => {
            hash_part(&mut hasher, b"attr")?;
            hash_part(&mut hasher, a.as_bytes())?;
        }
        None => {
            hash_part(&mut hasher, b"full")?;
        }
    }
    let count = u64::try_from(deps.len()).map_err(|_| DiceError::EvalFailed("dep count overflow".into()))?;
    hasher.update(&count.to_le_bytes());
    for (path, digest) in deps {
        hash_part(&mut hasher, path.as_os_str().as_encoded_bytes())?;
        hash_part(&mut hasher, digest.as_bytes())?;
    }
    Ok(format!("blake3:{}", hasher.finalize().to_hex()))
}

fn hash_part(hasher: &mut blake3::Hasher, bytes: &[u8]) -> Result<(), DiceError> {
    let len = u64::try_from(bytes.len()).map_err(|_| DiceError::EvalFailed("hash part length overflow".into()))?;
    hasher.update(&len.to_le_bytes());
    hasher.update(bytes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest_of(path: &Path) -> String {
        hash_bytes(&std::fs::read(path).unwrap())
    }

    #[test]
    fn roundtrip_across_fresh_cache_instances_and_leaf_invalidation() {
        let src = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();

        let leaf = src.path().join("leaf.ncl");
        let entry = src.path().join("entry.ncl");
        std::fs::write(&leaf, "{ x = 1 }\n").unwrap();
        std::fs::write(&entry, "import \"leaf.ncl\"\n").unwrap();

        let canon_leaf = std::fs::canonicalize(&leaf).unwrap();
        let canon_entry = std::fs::canonicalize(&entry).unwrap();

        let mut deps = BTreeMap::new();
        deps.insert(canon_leaf.clone(), digest_of(&canon_leaf));
        deps.insert(canon_entry.clone(), digest_of(&canon_entry));

        let writer = PersistentDepGraphCache::open(cache_dir.path(), DepGraphCacheConfig::default()).unwrap();
        assert_eq!(writer.lookup_verified("target:entry:full", None), DepGraphLookup::Miss);

        let stored = writer.store(&canon_entry, None, "target:entry:full", deps, br#"{"x":1}"#.to_vec()).unwrap();
        assert_eq!(stored.payload, br#"{"x":1}"#);

        // Fresh instance hits L2 disk cache with zero recompute.
        let reader = PersistentDepGraphCache::open(cache_dir.path(), DepGraphCacheConfig::default()).unwrap();
        let shared = SharedFileDigestCache::new();
        match reader.lookup_verified("target:entry:full", Some(&shared)) {
            DepGraphLookup::Hit(hit) => {
                assert_eq!(hit.payload, br#"{"x":1}"#);
                assert_eq!(hit.value_blake3, stored.value_blake3);
                assert_eq!(hit.deps_blake3, stored.deps_blake3);
            }
            other => panic!("expected Hit, got {other:?}"),
        }
        assert_eq!(reader.stats().hits, 1);

        // Single-byte edit to leaf invalidates deterministically!
        std::fs::write(&leaf, "{ x = 2 }\n").unwrap();
        let after_edit = PersistentDepGraphCache::open(cache_dir.path(), DepGraphCacheConfig::default()).unwrap();
        match after_edit.lookup_verified("target:entry:full", None) {
            DepGraphLookup::Invalidated { changed_files } => {
                assert_eq!(changed_files, vec![canon_leaf]);
            }
            other => panic!("expected Invalidated, got {other:?}"),
        }
        assert_eq!(after_edit.stats().invalidated, 1);
    }

    #[test]
    fn corrupt_and_tampered_cache_entries_fail_closed() {
        let src = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let entry = src.path().join("entry.ncl");
        std::fs::write(&entry, "{ ok = true }\n").unwrap();
        let canon = std::fs::canonicalize(&entry).unwrap();

        let mut deps = BTreeMap::new();
        deps.insert(canon.clone(), digest_of(&canon));

        let cache = PersistentDepGraphCache::open(cache_dir.path(), DepGraphCacheConfig::default()).unwrap();
        cache.store(&canon, Some("ok"), "k1", deps, b"true".to_vec()).unwrap();
        let path = cache.entry_path_for_target("k1");

        // 1. Truncated JSON.
        std::fs::write(&path, b"{\"schema\":\"mantle").unwrap();
        assert!(matches!(cache.lookup_verified("k1", None), DepGraphLookup::Corrupt { .. }));

        // 2. Tampered payload with mismatched value_blake3.
        let mut deps2 = BTreeMap::new();
        deps2.insert(canon.clone(), digest_of(&canon));
        cache.store(&canon, Some("ok"), "k1", deps2, b"true".to_vec()).unwrap();
        let mut doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        doc["payload"]["data"] = serde_json::Value::String("false".into());
        std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(matches!(cache.lookup_verified("k1", None), DepGraphLookup::Corrupt { .. }));

        // 3. Unknown extra field rejected by deny_unknown_fields.
        let mut deps3 = BTreeMap::new();
        deps3.insert(canon.clone(), digest_of(&canon));
        cache.store(&canon, Some("ok"), "k1", deps3, b"true".to_vec()).unwrap();
        let mut doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        doc["injected"] = serde_json::Value::Bool(true);
        std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(matches!(cache.lookup_verified("k1", None), DepGraphLookup::Corrupt { .. }));
        assert_eq!(cache.stats().corrupt_entries, 3);
    }

    #[test]
    fn enforces_max_entries_pruning_and_max_entry_bytes() {
        let src = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let entry = src.path().join("entry.ncl");
        std::fs::write(&entry, "{ ok = true }\n").unwrap();
        let canon = std::fs::canonicalize(&entry).unwrap();

        let cfg = DepGraphCacheConfig {
            max_entries: 2,
            max_entry_bytes: 2048,
            ..DepGraphCacheConfig::default()
        };
        let cache = PersistentDepGraphCache::open(cache_dir.path(), cfg).unwrap();

        for idx in 0..4 {
            let mut deps = BTreeMap::new();
            deps.insert(canon.clone(), digest_of(&canon));
            cache
                .store(&canon, None, &format!("target-{idx}"), deps, format!("{{\"i\":{idx}}}").into_bytes())
                .unwrap();
        }
        let count = std::fs::read_dir(cache_dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(SNAPSHOT_SUFFIX)))
            .count();
        assert!(count <= 2, "expected <= 2 retained disk entries, found {count}");
        assert!(cache.stats().pruned_entries >= 2);

        // Oversized payload fails closed.
        let mut deps = BTreeMap::new();
        deps.insert(canon.clone(), digest_of(&canon));
        let oversized = vec![b'a'; 4096];
        assert!(cache.store(&canon, None, "too-big", deps, oversized).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_cache_dir_and_symlink_entry_fail_closed() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_cache = dir.path().join("real");
        let link_cache = dir.path().join("link");
        std::fs::create_dir_all(&real_cache).unwrap();
        symlink(&real_cache, &link_cache).unwrap();

        assert!(PersistentDepGraphCache::open(&link_cache, DepGraphCacheConfig::default()).is_err());

        // Symlinked entry file inside real cache dir must fail closed on lookup and store.
        let cache = PersistentDepGraphCache::open(&real_cache, DepGraphCacheConfig::default()).unwrap();
        let entry = dir.path().join("entry.ncl");
        std::fs::write(&entry, "{ v = 1 }").unwrap();
        let canon = std::fs::canonicalize(&entry).unwrap();

        let outside = dir.path().join("outside.json");
        std::fs::write(&outside, "{}").unwrap();
        let entry_path = cache.entry_path_for_target("sym-target");
        symlink(&outside, &entry_path).unwrap();

        assert!(matches!(cache.lookup_verified("sym-target", None), DepGraphLookup::Corrupt { .. }));
        let mut deps = BTreeMap::new();
        deps.insert(canon.clone(), digest_of(&canon));
        assert!(cache.store(&canon, None, "sym-target", deps, b"1".to_vec()).is_err());
        assert!(cache.stats().rejected_symlinks >= 2);
    }
}
