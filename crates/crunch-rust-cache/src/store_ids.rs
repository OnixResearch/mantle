//! Daemon-memoized store-file `IDS` identity cache and on-disk `$ABSENT_LOG`
//! header-shadowing revalidator for C/C++ compile caching.
//!
//! Security & resource bounds:
//! - Zero `unsafe` code (`#![forbid(unsafe_code)]`).
//! - Strictly confines store lookups to configured immutable store roots via pure syntactic
//!   validation plus bounded component-by-component symlink resolution and `O_NOFOLLOW` open
//!   checks, ensuring symlinks escaping the store root are rejected without ever reading or hashing
//!   external targets.
//! - Streams file contents in bounded 64 KiB chunks into `blake3::Hasher`.
//! - Bounds memoized entries via deterministic clock (second-chance) eviction.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

pub use crunch_rust_cache_core::store_ids::AbsentLookupEntry;
pub use crunch_rust_cache_core::store_ids::AbsentLookupLog;
pub use crunch_rust_cache_core::store_ids::COMPACT_DIGEST_BYTES;
pub use crunch_rust_cache_core::store_ids::COMPACT_HEX_CHARS;
pub use crunch_rust_cache_core::store_ids::COMPACT_IDENTITY_PREFIX;
pub use crunch_rust_cache_core::store_ids::DEFAULT_STORE_ROOTS;
pub use crunch_rust_cache_core::store_ids::FULL_HEX_CHARS;
pub use crunch_rust_cache_core::store_ids::FULL_IDENTITY_PREFIX;
pub use crunch_rust_cache_core::store_ids::MAX_ABSENT_LOG_BYTES;
pub use crunch_rust_cache_core::store_ids::MAX_ABSENT_LOOKUPS;
pub use crunch_rust_cache_core::store_ids::MAX_PATH_BYTES;
pub use crunch_rust_cache_core::store_ids::MAX_STORE_ROOTS;
pub use crunch_rust_cache_core::store_ids::ManifestValidationOutcome;
pub use crunch_rust_cache_core::store_ids::StoreFileIdentity;
pub use crunch_rust_cache_core::store_ids::StoreFileStamp;
pub use crunch_rust_cache_core::store_ids::StoreIdError;
pub use crunch_rust_cache_core::store_ids::StoreRootConfinement;
pub use crunch_rust_cache_core::store_ids::validate_input_path;
pub use crunch_rust_cache_core::store_ids::validate_manifest_snapshot;

/// Default maximum number of entries retained in [`StoreIdentityMemo`].
pub const DEFAULT_MEMO_MAX_ENTRIES: usize = 65_536;

/// Bounded streaming buffer size (64 KiB) used when hashing files.
const HASH_READ_BUFFER_BYTES: usize = 65_536;

/// Maximum symlink hops followed while resolving a store-confined path.
const MAX_SYMLINK_HOPS: usize = 40;

/// Observability counters and capacity snapshot for [`StoreIdentityMemo`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreIdentityMemoStats {
    pub entries: usize,
    pub max_entries: usize,
    pub memo_hits: u64,
    pub memo_misses: u64,
    pub evictions: u64,
    pub invalidations: u64,
}

#[derive(Debug, Clone)]
struct MemoSlot {
    path: String,
    stamp: StoreFileStamp,
    identity: StoreFileIdentity,
    referenced: bool,
}

#[derive(Debug)]
struct StoreIdentityMemoState {
    max_entries: usize,
    slots: Vec<MemoSlot>,
    index: HashMap<String, usize>,
    clock_hand: usize,
    memo_hits: u64,
    memo_misses: u64,
    evictions: u64,
    invalidations: u64,
}

impl StoreIdentityMemoState {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            slots: Vec::new(),
            index: HashMap::new(),
            clock_hand: 0,
            memo_hits: 0,
            memo_misses: 0,
            evictions: 0,
            invalidations: 0,
        }
    }

    fn lookup(&mut self, canonical_path: &str, stamp: StoreFileStamp) -> Option<StoreFileIdentity> {
        let &slot_idx = self.index.get(canonical_path)?;
        let slot = &mut self.slots[slot_idx];
        if slot.stamp == stamp {
            slot.referenced = true;
            self.memo_hits = self.memo_hits.saturating_add(1);
            return Some(slot.identity);
        }
        None
    }

    fn record_miss(
        &mut self,
        canonical_path: String,
        stamp: StoreFileStamp,
        identity: StoreFileIdentity,
        should_cache: bool,
    ) {
        self.memo_misses = self.memo_misses.saturating_add(1);
        if !should_cache || self.max_entries == 0 {
            return;
        }
        if let Some(&slot_idx) = self.index.get(&canonical_path) {
            let slot = &mut self.slots[slot_idx];
            if slot.stamp != stamp {
                self.invalidations = self.invalidations.saturating_add(1);
            }
            slot.stamp = stamp;
            slot.identity = identity;
            slot.referenced = true;
            debug_assert_eq!(self.slots.len(), self.index.len());
            debug_assert!(self.slots.len() <= self.max_entries);
            return;
        }
        if self.slots.len() < self.max_entries {
            let slot_idx = self.slots.len();
            self.slots.push(MemoSlot {
                path: canonical_path.clone(),
                stamp,
                identity,
                referenced: true,
            });
            self.index.insert(canonical_path, slot_idx);
            debug_assert_eq!(self.slots.len(), self.index.len());
            debug_assert!(self.slots.len() <= self.max_entries);
            return;
        }
        // Deterministic clock (second-chance) eviction.
        let capacity = self.slots.len();
        loop {
            let idx = self.clock_hand % capacity;
            if self.slots[idx].referenced {
                self.slots[idx].referenced = false;
                self.clock_hand = (idx + 1) % capacity;
            } else {
                let evicted_path = std::mem::replace(&mut self.slots[idx].path, canonical_path.clone());
                self.index.remove(&evicted_path);
                self.slots[idx].stamp = stamp;
                self.slots[idx].identity = identity;
                self.slots[idx].referenced = true;
                self.index.insert(canonical_path, idx);
                self.clock_hand = (idx + 1) % capacity;
                self.evictions = self.evictions.saturating_add(1);
                break;
            }
        }
        debug_assert_eq!(self.slots.len(), self.index.len());
        debug_assert!(self.slots.len() <= self.max_entries);
    }

    fn stats(&self) -> StoreIdentityMemoStats {
        StoreIdentityMemoStats {
            entries: self.slots.len(),
            max_entries: self.max_entries,
            memo_hits: self.memo_hits,
            memo_misses: self.memo_misses,
            evictions: self.evictions,
            invalidations: self.invalidations,
        }
    }

    fn clear(&mut self) {
        self.slots.clear();
        self.index.clear();
        self.clock_hand = 0;
    }
}

/// Thread-safe, bounded store-file `IDS` identity memoization cache.
///
/// Keyed by `(canonical_path, StoreFileStamp)` so repeated lookups of immutable
/// store headers skip file reads and BLAKE3 hashing while GC + rebuild at the
/// same path automatically invalidates stale entries.
#[derive(Debug)]
pub struct StoreIdentityMemo {
    confinement: StoreRootConfinement,
    state: Mutex<StoreIdentityMemoState>,
}

impl StoreIdentityMemo {
    /// Create a memo cache with [`DEFAULT_MEMO_MAX_ENTRIES`] capacity.
    #[must_use]
    pub fn new(confinement: StoreRootConfinement) -> Self {
        Self::with_capacity(confinement, DEFAULT_MEMO_MAX_ENTRIES)
    }

    /// Create a memo cache with an explicit bounded entry capacity.
    #[must_use]
    pub fn with_capacity(confinement: StoreRootConfinement, max_entries: usize) -> Self {
        Self {
            confinement,
            state: Mutex::new(StoreIdentityMemoState::new(max_entries)),
        }
    }

    /// Create a memo cache confined to `/mantle/store` and `/nix/store`.
    #[must_use]
    pub fn default_store_roots() -> Self {
        Self::new(StoreRootConfinement::default_store_roots())
    }

    /// Borrow the store-root confinement policy.
    #[must_use]
    pub fn confinement(&self) -> &StoreRootConfinement {
        &self.confinement
    }

    /// Current number of cached store-file entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock_state().slots.len()
    }

    /// Whether the memo cache currently holds zero entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Maximum configured number of entries retained in this memo cache.
    #[must_use]
    pub fn max_entries(&self) -> usize {
        self.lock_state().max_entries
    }

    /// Snapshot current hit/miss/eviction/invalidation counters and occupancy.
    #[must_use]
    pub fn stats(&self) -> StoreIdentityMemoStats {
        self.lock_state().stats()
    }

    /// Evict all cached entries without modifying the confinement policy.
    pub fn clear(&self) {
        self.lock_state().clear();
    }

    /// Look up or compute the [`StoreFileIdentity`] of a store-confined file.
    ///
    /// Returns:
    /// - `Ok(Some(identity))` for a regular file strictly inside an allowed store root.
    /// - `Ok(None)` if the path does not exist or resolves to a non-regular file (directory, FIFO,
    ///   socket, or device).
    /// - `Err(StoreIdError::InvalidPath | OutsideStoreRoot | SymlinkEscape | SymlinkLoop)` if
    ///   confinement is violated — external files are NEVER opened or hashed.
    pub fn identity_of(&self, path: &Path) -> Result<Option<StoreFileIdentity>, StoreIdError> {
        let path_str = path.to_str().ok_or_else(|| StoreIdError::InvalidPath {
            path: path.display().to_string(),
            reason: "non-utf8-path",
        })?;
        let matched_root = self.confinement.matching_root(path_str)?;
        if path_str.ends_with('/') {
            // Trailing slash names a directory, never a regular file.
            return Ok(None);
        }

        let Some((canonical_path, canonical_str, stat_meta)) =
            resolve_confined_regular_file(&self.confinement, matched_root, path_str)?
        else {
            return Ok(None);
        };

        let stat_stamp = stamp_from_metadata(&stat_meta);
        if let Some(hit) = self.lock_state().lookup(&canonical_str, stat_stamp) {
            return Ok(Some(hit));
        }

        // Cache miss: open with O_NOFOLLOW to close TOCTOU symlink swaps,
        // verify regular file via fstat, and stream-hash in 64 KiB chunks.
        let Some((file, open_meta)) = open_regular_file_nofollow(&canonical_path, path_str)? else {
            return Ok(None);
        };
        let open_stamp = stamp_from_metadata(&open_meta);
        if open_stamp != stat_stamp
            && let Some(hit) = self.lock_state().lookup(&canonical_str, open_stamp)
        {
            return Ok(Some(hit));
        }

        let (identity, post_meta) = hash_open_file_streaming(file, path_str)?;
        let post_stamp = stamp_from_metadata(&post_meta);
        // Only cache when the file stamp remained stable across the entire
        // streaming read so a concurrent mutation never poisons the memo.
        let stable_read = post_stamp == open_stamp;
        self.lock_state().record_miss(canonical_str, open_stamp, identity, stable_read);
        Ok(Some(identity))
    }

    /// Batched `IDS` identity lookup matching `ecd`-style bulk header checks.
    #[must_use]
    pub fn batch_identities(&self, paths: &[PathBuf]) -> Vec<Result<Option<StoreFileIdentity>, StoreIdError>> {
        paths.iter().map(|path| self.identity_of(path)).collect()
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, StoreIdentityMemoState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Check every recorded negative header lookup path in `log` via
/// `symlink_metadata`.
///
/// Returns `Some(path)` for the first canonically ordered previously-absent
/// path that now exists on disk (or fails stat with a non-missing error,
/// failing closed), indicating header-shadowing invalidation.
#[must_use]
pub fn check_absent_lookups_on_disk(log: &AbsentLookupLog) -> Option<String> {
    for entry in log.entries() {
        if absent_path_now_exists(Path::new(entry.as_str())) {
            return Some(entry.path.clone());
        }
    }
    None
}

/// Revalidate a cached C/C++ compile manifest against current on-disk state.
///
/// Combines:
/// 1. Negative header lookup (`$ABSENT_LOG`) shadowing checks.
/// 2. Fast daemon-memoized store `IDS` lookups for inputs inside `memo.confinement()`.
/// 3. Direct bounded 64 KiB streaming BLAKE3 hashing for non-store build-tree inputs.
pub fn revalidate_cc_manifest_on_disk(
    memo: &StoreIdentityMemo,
    present_inputs: &BTreeMap<String, StoreFileIdentity>,
    absent_log: &AbsentLookupLog,
) -> Result<ManifestValidationOutcome, StoreIdError> {
    let mut observed_absent_exists = BTreeSet::new();
    if let Some(shadowed_path) = check_absent_lookups_on_disk(absent_log) {
        observed_absent_exists.insert(shadowed_path);
        return Ok(validate_manifest_snapshot(present_inputs, absent_log, &BTreeMap::new(), &observed_absent_exists));
    }

    let mut observed_present = BTreeMap::new();
    for (path, expected_identity) in present_inputs {
        validate_input_path(path)?;
        let observed = if memo.confinement().is_within_store(path) {
            memo.identity_of(Path::new(path))?
        } else {
            hash_regular_file_on_disk(Path::new(path))?
        };
        let matched = observed.is_some_and(|id| &id == expected_identity);
        observed_present.insert(path.clone(), observed);
        if !matched {
            break;
        }
    }

    Ok(validate_manifest_snapshot(present_inputs, absent_log, &observed_present, &observed_absent_exists))
}

fn absent_path_now_exists(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => false,
        // Fail closed on unexpected permission/I/O errors so we never falsely
        // validate a cache entry when existence cannot be disproven.
        Err(_) => true,
    }
}

/// Resolve `path_str` component-by-component strictly within `confinement`.
///
/// Any symlink whose absolute or relative target leaves all allowed store roots
/// (including dangling symlinks and intermediate directory symlinks) fails
/// immediately with [`StoreIdError::SymlinkEscape`] without opening or reading
/// any external target.
fn resolve_confined_regular_file(
    confinement: &StoreRootConfinement,
    initial_root: &str,
    path_str: &str,
) -> Result<Option<(PathBuf, String, fs::Metadata)>, StoreIdError> {
    let Some(mut current_root) = canonicalize_existing_root(initial_root)? else {
        return Ok(None);
    };
    let mut current = current_root.clone();

    let relative_tail =
        path_str.strip_prefix(initial_root).and_then(|rest| rest.strip_prefix('/')).ok_or_else(|| {
            StoreIdError::OutsideStoreRoot {
                path: path_str.to_string(),
            }
        })?;
    let mut pending: VecDeque<String> = relative_tail.split('/').map(ToString::to_string).collect();
    let mut symlink_hops = 0_usize;

    while let Some(segment) = pending.pop_front() {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if current == current_root || !current.starts_with(&current_root) {
                return Err(StoreIdError::SymlinkEscape {
                    path: path_str.to_string(),
                    resolved: current.join("..").display().to_string(),
                });
            }
            current.pop();
            continue;
        }

        let next = current.join(&segment);
        let meta = match fs::symlink_metadata(&next) {
            Ok(meta) => meta,
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            Err(error) => {
                return Err(StoreIdError::Io {
                    path: path_str.to_string(),
                    detail: error.to_string(),
                });
            }
        };

        if meta.file_type().is_symlink() {
            symlink_hops = symlink_hops.saturating_add(1);
            if symlink_hops > MAX_SYMLINK_HOPS {
                return Err(StoreIdError::SymlinkLoop {
                    path: path_str.to_string(),
                    max_hops: MAX_SYMLINK_HOPS,
                });
            }
            let target = fs::read_link(&next).map_err(|error| StoreIdError::Io {
                path: path_str.to_string(),
                detail: error.to_string(),
            })?;
            let target_str = target.to_str().ok_or_else(|| StoreIdError::InvalidPath {
                path: path_str.to_string(),
                reason: "non-utf8-symlink-target",
            })?;
            if target_str.is_empty() || target_str.as_bytes().contains(&0) {
                return Err(StoreIdError::InvalidPath {
                    path: path_str.to_string(),
                    reason: "invalid-symlink-target",
                });
            }
            if target_str.starts_with('/') {
                let Some((matched_canonical_root, tail)) = match_allowed_root_for_symlink(confinement, target_str)?
                else {
                    return Err(StoreIdError::SymlinkEscape {
                        path: path_str.to_string(),
                        resolved: target_str.to_string(),
                    });
                };
                current_root = matched_canonical_root;
                current = current_root.clone();
                if !tail.is_empty() {
                    prepend_segments(&mut pending, tail);
                }
            } else {
                prepend_segments(&mut pending, target_str);
            }
            continue;
        }

        current = next;
        if !pending.is_empty() && !meta.is_dir() {
            return Ok(None);
        }
    }

    if current == current_root || !current.starts_with(&current_root) {
        return Err(StoreIdError::SymlinkEscape {
            path: path_str.to_string(),
            resolved: current.display().to_string(),
        });
    }

    let final_meta = match fs::symlink_metadata(&current) {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => {
            return Err(StoreIdError::Io {
                path: path_str.to_string(),
                detail: error.to_string(),
            });
        }
    };
    if final_meta.file_type().is_symlink() {
        return Err(StoreIdError::SymlinkEscape {
            path: path_str.to_string(),
            resolved: current.display().to_string(),
        });
    }
    if !final_meta.file_type().is_file() {
        return Ok(None);
    }

    let canonical_str = current
        .to_str()
        .ok_or_else(|| StoreIdError::InvalidPath {
            path: path_str.to_string(),
            reason: "non-utf8-canonical-path",
        })?
        .to_string();
    Ok(Some((current, canonical_str, final_meta)))
}

fn canonicalize_existing_root(root: &str) -> Result<Option<PathBuf>, StoreIdError> {
    match fs::canonicalize(root) {
        Ok(canonical) => Ok(Some(canonical)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StoreIdError::Io {
            path: root.to_string(),
            detail: error.to_string(),
        }),
    }
}

/// Match an absolute symlink target against allowed store roots (checking both
/// configured prefixes and their canonicalized on-disk paths, preferring the
/// longest matching prefix).
fn match_allowed_root_for_symlink<'a>(
    confinement: &StoreRootConfinement,
    target_str: &'a str,
) -> Result<Option<(PathBuf, &'a str)>, StoreIdError> {
    let mut best: Option<(usize, PathBuf, &'a str)> = None;
    for root in confinement.roots() {
        let Some(canonical_root) = canonicalize_existing_root(root)? else {
            continue;
        };
        let canonical_str = canonical_root.to_str().map(ToString::to_string);
        let candidates = [Some(root.as_str()), canonical_str.as_deref()];
        for candidate in candidates.into_iter().flatten() {
            if let Some(tail) = strip_root_prefix(target_str, candidate) {
                let prefix_len = candidate.len();
                let replace = best.as_ref().is_none_or(|(best_len, _, _)| prefix_len > *best_len);
                if replace {
                    best = Some((prefix_len, canonical_root.clone(), tail));
                }
            }
        }
    }
    Ok(best.map(|(_, canonical_root, tail)| (canonical_root, tail)))
}

fn strip_root_prefix<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    if path == root {
        return Some("");
    }
    let rest = path.strip_prefix(root)?;
    rest.strip_prefix('/')
}

fn prepend_segments(pending: &mut VecDeque<String>, relative: &str) {
    for segment in relative.split('/').rev() {
        if !segment.is_empty() {
            pending.push_front(segment.to_string());
        }
    }
}

fn open_regular_file_nofollow(path: &Path, original_path: &str) -> Result<Option<(File, fs::Metadata)>, StoreIdError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(StoreIdError::SymlinkEscape {
                path: original_path.to_string(),
                resolved: path.display().to_string(),
            });
        }
        Err(error) => {
            return Err(StoreIdError::Io {
                path: original_path.to_string(),
                detail: error.to_string(),
            });
        }
    };
    let metadata = file.metadata().map_err(|error| StoreIdError::Io {
        path: original_path.to_string(),
        detail: error.to_string(),
    })?;
    if !metadata.file_type().is_file() {
        return Ok(None);
    }
    Ok(Some((file, metadata)))
}

fn hash_regular_file_on_disk(path: &Path) -> Result<Option<StoreFileIdentity>, StoreIdError> {
    let path_str = path.display().to_string();
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => {
            return Err(StoreIdError::Io {
                path: path_str,
                detail: error.to_string(),
            });
        }
    };
    if !meta.file_type().is_file() {
        return Ok(None);
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(StoreIdError::Io {
                path: path_str,
                detail: error.to_string(),
            });
        }
    };
    let open_meta = file.metadata().map_err(|error| StoreIdError::Io {
        path: path_str.clone(),
        detail: error.to_string(),
    })?;
    if !open_meta.file_type().is_file() {
        return Ok(None);
    }
    let (identity, _) = hash_open_file_streaming(file, &path_str)?;
    Ok(Some(identity))
}

fn hash_open_file_streaming(
    mut file: File,
    path_for_error: &str,
) -> Result<(StoreFileIdentity, fs::Metadata), StoreIdError> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; HASH_READ_BUFFER_BYTES];
    loop {
        let bytes_read = file.read(&mut buffer).map_err(|error| StoreIdError::Io {
            path: path_for_error.to_string(),
            detail: error.to_string(),
        })?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }
    let post_meta = file.metadata().map_err(|error| StoreIdError::Io {
        path: path_for_error.to_string(),
        detail: error.to_string(),
    })?;
    Ok((StoreFileIdentity::from_blake3_hash(hasher.finalize()), post_meta))
}

#[cfg(unix)]
fn stamp_from_metadata(metadata: &fs::Metadata) -> StoreFileStamp {
    use std::os::unix::fs::MetadataExt as _;
    StoreFileStamp {
        dev: metadata.dev(),
        ino: metadata.ino(),
        size: metadata.len(),
        mtime_sec: metadata.mtime(),
        mtime_nsec: metadata.mtime_nsec(),
    }
}

#[cfg(not(unix))]
fn stamp_from_metadata(metadata: &fs::Metadata) -> StoreFileStamp {
    let (mtime_sec, mtime_nsec) = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or((0, 0), |duration| (duration.as_secs() as i64, i64::from(duration.subsec_nanos())));
    StoreFileStamp {
        dev: 0,
        ino: 0,
        size: metadata.len(),
        mtime_sec,
        mtime_nsec,
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn unit_memo_streams_large_file_over_chunk_boundary() {
        let dir = TempDir::new().expect("tempdir");
        let store = dir.path().join("store");
        fs::create_dir_all(&store).expect("create store");
        let payload: Vec<u8> = (0..(HASH_READ_BUFFER_BYTES * 3 + 137)).map(|i| (i % 251) as u8).collect();
        let file_path = store.join("big.h");
        fs::write(&file_path, &payload).expect("write payload");

        let confinement = StoreRootConfinement::new([store.to_str().expect("utf8")]).expect("confinement");
        let memo = StoreIdentityMemo::new(confinement);
        let id = memo.identity_of(&file_path).expect("lookup").expect("present");
        assert_eq!(id, StoreFileIdentity::hash_bytes(&payload));
        assert_eq!(memo.stats().memo_misses, 1);
        assert_eq!(memo.stats().memo_hits, 0);

        let id2 = memo.identity_of(&file_path).expect("lookup 2").expect("present");
        assert_eq!(id2, id);
        assert_eq!(memo.stats().memo_hits, 1);
        assert_eq!(memo.stats().memo_misses, 1);
    }

    #[test]
    fn unit_memo_returns_none_for_missing_and_directory() {
        let dir = TempDir::new().expect("tempdir");
        let store = dir.path().join("store");
        let subdir = store.join("include");
        fs::create_dir_all(&subdir).expect("create subdir");

        let confinement = StoreRootConfinement::new([store.to_str().expect("utf8")]).expect("confinement");
        let memo = StoreIdentityMemo::new(confinement);

        assert_eq!(memo.identity_of(&subdir).expect("dir lookup"), None);
        assert_eq!(memo.identity_of(&store.join("missing.h")).expect("missing lookup"), None);
        assert_eq!(memo.len(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn unit_memo_allows_intra_store_symlink_and_rejects_loop() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().expect("tempdir");
        let store = dir.path().join("store");
        fs::create_dir_all(store.join("a")).expect("dir a");
        fs::create_dir_all(store.join("b")).expect("dir b");
        let real = store.join("b/real.h");
        fs::write(&real, b"abc").expect("write real");
        let link = store.join("a/link.h");
        symlink("../b/real.h", &link).expect("intra-store symlink");

        let loop_a = store.join("loop_a");
        let loop_b = store.join("loop_b");
        symlink(&loop_b, &loop_a).expect("loop a");
        symlink(&loop_a, &loop_b).expect("loop b");

        let confinement = StoreRootConfinement::new([store.to_str().expect("utf8")]).expect("confinement");
        let memo = StoreIdentityMemo::new(confinement);

        let id = memo.identity_of(&link).expect("intra-store symlink ok").expect("present");
        assert_eq!(id.compact_ekacache_id(), "C:6437b3ac38465133ffb63b75273a8db5");
        assert!(matches!(memo.identity_of(&loop_a), Err(StoreIdError::SymlinkLoop { .. })));
    }
}
