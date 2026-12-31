//! Content-addressed file tracking and shared BLAKE3 digest caching that feed
//! real changes into a [`DiceEngine`].

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::RwLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::UNIX_EPOCH;

use crate::engine::DiceEngine;
use crate::engine::DiceError;
use crate::engine::DiceKey;
use crate::engine::hash_bytes;

/// Default maximum size of a single tracked file (16 MiB).
pub const DEFAULT_MAX_TRACKED_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Default maximum cumulative bytes hashed in one [`SharedFileDigestCache`] (128 MiB).
pub const DEFAULT_MAX_SHARED_DIGEST_BYTES: u64 = 128 * 1024 * 1024;

/// Default maximum number of distinct files retained in one [`SharedFileDigestCache`].
pub const DEFAULT_MAX_SHARED_DIGEST_FILES: usize = 4_096;

/// Bounds and symlink policy for [`FileTracker`] and [`SharedFileDigestCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileTrackerConfig {
    /// Maximum byte size accepted for any single tracked file.
    pub max_file_bytes: u64,
    /// When `true`, reject symlinks directly at the tracked path (fail-closed).
    pub reject_symlinks: bool,
}

impl Default for FileTrackerConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_TRACKED_FILE_BYTES,
            reject_symlinks: false,
        }
    }
}

/// Tracks files by BLAKE3 content digest. mtime-only changes (`touch`) are ignored.
pub struct FileTracker {
    engine: DiceEngine,
    digests: BTreeMap<PathBuf, String>,
    config: FileTrackerConfig,
}

impl FileTracker {
    pub fn new(engine: DiceEngine) -> Self {
        Self::with_config(engine, FileTrackerConfig::default())
    }

    /// Create a [`FileTracker`] with explicit byte-size and symlink bounds.
    pub fn with_config(engine: DiceEngine, config: FileTrackerConfig) -> Self {
        Self {
            engine,
            digests: BTreeMap::new(),
            config,
        }
    }

    /// Start tracking `path`, loading its content into the engine.
    pub fn track(&mut self, path: impl AsRef<Path>) -> Result<DiceKey, DiceError> {
        let path = path.as_ref().to_path_buf();
        let bytes = read_bounded(&path, self.config.max_file_bytes, self.config.reject_symlinks)?;
        self.digests.insert(path.clone(), hash_bytes(&bytes));
        let key = DiceKey::FileContent(path);
        self.engine.commit_changes(vec![(key.clone(), bytes)]);
        Ok(key)
    }

    /// Stop tracking `path` (its engine node is left in place).
    pub fn untrack(&mut self, path: &Path) -> bool {
        self.digests.remove(path).is_some()
    }

    /// Currently tracked paths.
    pub fn tracked(&self) -> impl Iterator<Item = &PathBuf> {
        self.digests.keys()
    }

    /// Return the last recorded `blake3:<64-hex>` digest for `path`, if tracked.
    pub fn digest(&self, path: &Path) -> Option<&str> {
        self.digests.get(path).map(String::as_str)
    }

    /// Recompute digests on disk; commit only files whose content truly changed.
    /// Returns the exact invalidated keys (empty for a no-op `touch`).
    pub fn refresh(&mut self) -> Result<Vec<DiceKey>, DiceError> {
        let mut updates = Vec::new();
        for (path, old) in &self.digests {
            let bytes = read_bounded(path, self.config.max_file_bytes, self.config.reject_symlinks)?;
            let hash = hash_bytes(&bytes);
            if hash != *old {
                updates.push((path.clone(), hash, bytes));
            }
        }
        let mut batch = Vec::with_capacity(updates.len());
        for (path, hash, bytes) in updates {
            self.digests.insert(path.clone(), hash);
            batch.push((DiceKey::FileContent(path), bytes));
        }
        Ok(self.engine.commit_changes(batch).changed)
    }
}

/// Content digest and metadata captured for one regular file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDigestRecord {
    /// Canonical filesystem path of the hashed file.
    pub canonical_path: PathBuf,
    /// Exact byte length hashed.
    pub len_bytes: u64,
    /// Modification time in nanoseconds since `UNIX_EPOCH` (0 if unavailable).
    pub mtime_ns: u64,
    /// Content digest formatted as `blake3:<64-hex>`.
    pub blake3: String,
}

/// Telemetry for [`SharedFileDigestCache`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SharedFileDigestStats {
    /// Number of files read from disk and BLAKE3-hashed.
    pub hashes_computed: u64,
    /// Number of lookups satisfied directly from the shared digest cache without re-hashing.
    pub cache_hits: u64,
    /// Number of distinct canonical files currently cached.
    pub tracked_files: usize,
}

#[derive(Default)]
struct SharedDigestState {
    by_canonical: BTreeMap<PathBuf, FileDigestRecord>,
    by_raw: BTreeMap<PathBuf, PathBuf>,
    total_bytes: u64,
}

struct SharedDigestInner {
    state: RwLock<SharedDigestState>,
    max_file_bytes: u64,
    max_total_bytes: u64,
    max_files: usize,
    reject_symlinks: bool,
    hashes_computed: AtomicU64,
    cache_hits: AtomicU64,
}

/// Thread-safe, bounded BLAKE3 file-digest cache shared across parallel batch
/// evaluations so shared imports are read and hashed at most once per batch.
#[derive(Clone)]
pub struct SharedFileDigestCache {
    inner: Arc<SharedDigestInner>,
}

impl Default for SharedFileDigestCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedFileDigestCache {
    /// Create a shared digest cache with default bounds (16 MiB/file, 128 MiB total, 4096 files).
    pub fn new() -> Self {
        Self::with_limits(
            DEFAULT_MAX_TRACKED_FILE_BYTES,
            DEFAULT_MAX_SHARED_DIGEST_BYTES,
            DEFAULT_MAX_SHARED_DIGEST_FILES,
            false,
        )
    }

    /// Create a shared digest cache with explicit bounds and symlink policy.
    pub fn with_limits(max_file_bytes: u64, max_total_bytes: u64, max_files: usize, reject_symlinks: bool) -> Self {
        assert!(max_file_bytes >= 1, "max_file_bytes must be >= 1");
        assert!(max_total_bytes >= 1, "max_total_bytes must be >= 1");
        assert!(max_files >= 1, "max_files must be >= 1");
        Self {
            inner: Arc::new(SharedDigestInner {
                state: RwLock::new(SharedDigestState::default()),
                max_file_bytes,
                max_total_bytes,
                max_files,
                reject_symlinks,
                hashes_computed: AtomicU64::new(0),
                cache_hits: AtomicU64::new(0),
            }),
        }
    }

    /// Return the BLAKE3 digest record for `path`, reading and hashing from disk at most once.
    pub fn digest_file(&self, path: &Path) -> Result<FileDigestRecord, DiceError> {
        // Fast path: raw path already resolved and cached.
        {
            let st = self.inner.state.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(canon) = st.by_raw.get(path)
                && let Some(rec) = st.by_canonical.get(canon)
            {
                self.inner.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(rec.clone());
            }
            if let Some(rec) = st.by_canonical.get(path) {
                self.inner.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(rec.clone());
            }
        }

        if self.inner.reject_symlinks {
            reject_symlink_path(path)?;
        }

        let canonical =
            std::fs::canonicalize(path).map_err(|e| DiceError::Io(format!("canonicalize {}: {e}", path.display())))?;

        // Second check by canonical path before reading disk.
        {
            let st = self.inner.state.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(rec) = st.by_canonical.get(&canonical) {
                self.inner.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(rec.clone());
            }
        }

        let record = hash_regular_file(&canonical, self.inner.max_file_bytes, self.inner.reject_symlinks)?;
        self.inner.hashes_computed.fetch_add(1, Ordering::Relaxed);

        let mut st = self.inner.state.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = st.by_canonical.get(&canonical) {
            return Ok(existing.clone());
        }
        if st.by_canonical.len() >= self.inner.max_files {
            return Err(DiceError::EvalFailed(format!(
                "shared file digest cache exceeded max_files bound ({})",
                self.inner.max_files
            )));
        }
        let next_total = st.total_bytes.saturating_add(record.len_bytes);
        if next_total > self.inner.max_total_bytes {
            return Err(DiceError::EvalFailed(format!(
                "shared file digest cache exceeded max_total_bytes bound ({})",
                self.inner.max_total_bytes
            )));
        }
        st.total_bytes = next_total;
        st.by_canonical.insert(canonical.clone(), record.clone());
        if path != canonical {
            st.by_raw.insert(path.to_path_buf(), canonical);
        }
        Ok(record)
    }

    /// Clear all cached digests (e.g. between epochs).
    pub fn clear(&self) {
        let mut st = self.inner.state.write().unwrap_or_else(PoisonError::into_inner);
        st.by_canonical.clear();
        st.by_raw.clear();
        st.total_bytes = 0;
    }

    /// Return cache telemetry.
    pub fn stats(&self) -> SharedFileDigestStats {
        let tracked_files = self.inner.state.read().unwrap_or_else(PoisonError::into_inner).by_canonical.len();
        SharedFileDigestStats {
            hashes_computed: self.inner.hashes_computed.load(Ordering::Relaxed),
            cache_hits: self.inner.cache_hits.load(Ordering::Relaxed),
            tracked_files,
        }
    }
}

pub(crate) fn reject_symlink_path(path: &Path) -> Result<(), DiceError> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| DiceError::Io(format!("{}: {e}", path.display())))?;
    if meta.file_type().is_symlink() {
        return Err(DiceError::EvalFailed(format!("symlink path rejected fail-closed: {}", path.display())));
    }
    Ok(())
}

pub(crate) fn read_bounded(path: &Path, max_file_bytes: u64, reject_symlinks: bool) -> Result<Vec<u8>, DiceError> {
    if reject_symlinks {
        reject_symlink_path(path)?;
    }
    let file = File::open(path).map_err(|e| DiceError::Io(format!("{}: {e}", path.display())))?;
    let meta = file.metadata().map_err(|e| DiceError::Io(format!("{}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(DiceError::EvalFailed(format!("tracked path is not a regular file: {}", path.display())));
    }
    if meta.len() > max_file_bytes {
        return Err(DiceError::EvalFailed(format!(
            "tracked file {} ({} bytes) exceeds limit ({max_file_bytes} bytes)",
            path.display(),
            meta.len()
        )));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(max_file_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| DiceError::Io(format!("{}: {e}", path.display())))?;
    let read_len = u64::try_from(bytes.len()).map_err(|_| DiceError::EvalFailed("file length overflow".into()))?;
    if read_len > max_file_bytes {
        return Err(DiceError::EvalFailed(format!(
            "tracked file {} exceeded read limit ({max_file_bytes} bytes)",
            path.display()
        )));
    }
    Ok(bytes)
}

pub(crate) fn hash_regular_file(
    canonical_path: &Path,
    max_file_bytes: u64,
    reject_symlinks: bool,
) -> Result<FileDigestRecord, DiceError> {
    if reject_symlinks {
        reject_symlink_path(canonical_path)?;
    }
    let file = File::open(canonical_path).map_err(|e| DiceError::Io(format!("{}: {e}", canonical_path.display())))?;
    let meta = file.metadata().map_err(|e| DiceError::Io(format!("{}: {e}", canonical_path.display())))?;
    if !meta.is_file() {
        return Err(DiceError::EvalFailed(format!("tracked path is not a regular file: {}", canonical_path.display())));
    }
    if meta.len() > max_file_bytes {
        return Err(DiceError::EvalFailed(format!(
            "tracked file {} ({} bytes) exceeds limit ({max_file_bytes} bytes)",
            canonical_path.display(),
            meta.len()
        )));
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));

    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(max_file_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| DiceError::Io(format!("{}: {e}", canonical_path.display())))?;
    let read_len = u64::try_from(bytes.len()).map_err(|_| DiceError::EvalFailed("file length overflow".into()))?;
    if read_len > max_file_bytes {
        return Err(DiceError::EvalFailed(format!(
            "tracked file {} exceeded read limit ({max_file_bytes} bytes)",
            canonical_path.display()
        )));
    }
    Ok(FileDigestRecord {
        canonical_path: canonical_path.to_path_buf(),
        len_bytes: read_len,
        mtime_ns,
        blake3: hash_bytes(&bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn touch_is_noop_real_edit_invalidates_exact_key() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, "alpha").unwrap();
        std::fs::write(&b, "beta").unwrap();

        let engine = DiceEngine::new();
        let mut tracker = FileTracker::new(engine.clone());
        let ka = tracker.track(&a).unwrap();
        let kb = tracker.track(&b).unwrap();
        assert_eq!(tracker.tracked().count(), 2);
        let epoch0 = engine.epoch();

        let node = DiceKey::EvalNode("len-a".into());
        let runs = Arc::new(AtomicU64::new(0));
        let (r, ka2) = (runs.clone(), ka.clone());
        engine.register_compute(&node, move |ctx| {
            let (r, ka2) = (r.clone(), ka2.clone());
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                Ok(ctx.eval(&ka2).await?.len().to_string().into_bytes())
            }
        });
        assert_eq!(engine.eval(&node).await.unwrap().as_slice(), b"5");

        // touch: rewrite identical content (new mtime).
        std::fs::write(&a, "alpha").unwrap();
        assert!(tracker.refresh().unwrap().is_empty(), "touch must invalidate nothing");
        assert_eq!(engine.epoch(), epoch0);
        engine.eval(&node).await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // real edit of a only.
        std::fs::write(&a, "alpha!!").unwrap();
        assert_eq!(tracker.refresh().unwrap(), vec![ka]);
        assert_eq!(engine.epoch(), epoch0 + 1);
        assert_eq!(engine.eval(&node).await.unwrap().as_slice(), b"7");
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        // b unchanged and untouched keys stay put.
        assert!(tracker.refresh().unwrap().is_empty());
        assert_eq!(engine.snapshot(&kb).unwrap().changed_at_epoch, epoch0);
    }

    #[test]
    fn missing_file_errors() {
        let mut t = FileTracker::new(DiceEngine::new());
        assert!(matches!(t.track("/definitely/not/here"), Err(DiceError::Io(_))));
    }

    #[test]
    fn deleted_file_fails_refresh_closed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x");
        std::fs::write(&p, "1").unwrap();
        let mut t = FileTracker::new(DiceEngine::new());
        t.track(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert!(matches!(t.refresh(), Err(DiceError::Io(_))));
        assert!(t.untrack(&p));
        assert!(t.refresh().unwrap().is_empty());
    }

    #[test]
    fn file_tracker_enforces_size_bound() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.ncl");
        std::fs::write(&big, vec![b'x'; 64]).unwrap();

        let mut tracker = FileTracker::with_config(DiceEngine::new(), FileTrackerConfig {
            max_file_bytes: 32,
            reject_symlinks: true,
        });
        assert!(matches!(tracker.track(&big), Err(DiceError::EvalFailed(_))));
    }

    #[test]
    fn shared_file_digest_cache_hashes_shared_import_once_across_threads() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared.ncl");
        std::fs::write(&shared, "{ version = \"1.0.0\" }\n").unwrap();

        let cache = SharedFileDigestCache::new();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let c = cache.clone();
                let p = shared.clone();
                std::thread::spawn(move || c.digest_file(&p).unwrap())
            })
            .collect();

        let results: Vec<FileDigestRecord> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        for r in &results {
            assert_eq!(r.blake3, results[0].blake3);
        }
        let st = cache.stats();
        assert_eq!(st.tracked_files, 1);
        // Subsequent lookups must be 100% cache hits with 0 extra disk hashes.
        let before_hashes = st.hashes_computed;
        for _ in 0..8 {
            let rec = cache.digest_file(&shared).unwrap();
            assert_eq!(rec.blake3, results[0].blake3);
        }
        let after = cache.stats();
        assert_eq!(after.hashes_computed, before_hashes);
        assert!(after.cache_hits >= 8);
    }
}
