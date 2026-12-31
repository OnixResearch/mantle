//! Daemon-memoized store-file `IDS` identity cache and on-disk `$ABSENT_LOG`
//! header-shadowing revalidator for C/C++ compile caching.
//!
//! Security & resource bounds:
//! - `#![deny(unsafe_code)]` across the entire module except the minimal, strictly documented
//!   `unix_openat` FFI wrapper for `open(2)`/`openat(2)`/ `fstat(2)`/`fstatat(2)`/`readlinkat(2)`.
//! - Strictly confines store lookups to configured immutable store roots via pure syntactic
//!   validation plus dirfd-anchored `openat(2)` component traversal with `O_NOFOLLOW` and
//!   `O_NONBLOCK`, eliminating parent-directory swap symlink TOCTOU and FIFO blocking DoS.
//! - Includes `ctime_sec`/`ctime_nsec` in `StoreFileStamp` to detect GC + rebuild inode reuse even
//!   when Nix/Mantle stores normalize `mtime` to `1`.
//! - Caches canonicalized root descriptors (`OwnedFd`) at construction time instead of calling
//!   `fs::canonicalize` on every lookup.
//! - Streams file contents in bounded 64 KiB chunks into `blake3::Hasher` up to an explicit byte
//!   cap (`DEFAULT_MAX_STORE_ID_FILE_BYTES = 512 MiB`).
//! - Bounds memoized entries via deterministic clock (second-chance) eviction.

#![deny(unsafe_code)]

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
use std::sync::OnceLock;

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

/// Default maximum single-file byte size hashed by [`StoreIdentityMemo`] and
/// [`hash_regular_file_on_disk`] (512 MiB).
pub const DEFAULT_MAX_STORE_ID_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Bounded streaming buffer size (64 KiB) used when hashing files.
const HASH_READ_BUFFER_BYTES: usize = 65_536;

/// Maximum symlink hops followed while resolving a store-confined path.
const MAX_SYMLINK_HOPS: usize = 40;

/// Maximum open directory descriptor depth retained during `openat` traversal.
#[cfg(unix)]
const MAX_DIR_DEPTH: usize = 128;

/// Maximum total path-component traversal steps before failing closed.
#[cfg(unix)]
const MAX_TRAVERSAL_STEPS: usize = 1_024;

/// Minimal, strictly audited Unix `openat(2)` / `fstat(2)` / `fstatat(2)` /
/// `readlinkat(2)` wrappers anchoring every lookup to an opened store-root
/// directory file descriptor.
#[cfg(unix)]
#[allow(unsafe_code)]
mod unix_openat {
    use std::ffi::CStr;
    use std::ffi::CString;
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd as _;
    use std::os::fd::BorrowedFd;
    use std::os::fd::FromRawFd as _;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;

    pub(super) enum ReadlinkError {
        TooLong,
        Io(io::Error),
    }

    pub(super) fn open_dir_root(path: &Path) -> io::Result<Option<OwnedFd>> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul-byte in root path"))?;
        // SAFETY: `c_path` is a valid NUL-terminated C string; `open` with
        // `O_RDONLY | O_DIRECTORY | O_CLOEXEC` requires no mode argument.
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) {
                return Ok(None);
            }
            return Err(err);
        }
        // SAFETY: `fd >= 0` is a newly created file descriptor owned exclusively by us.
        Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub(super) fn openat_dir_nofollow(dirfd: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
        // SAFETY: `dirfd` is a valid open directory fd and `name` is a valid
        // NUL-terminated C string; `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`
        // requires no mode argument.
        let fd = unsafe {
            libc::openat(
                dirfd.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd >= 0` is a newly created file descriptor owned exclusively by us.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub(super) fn openat_leaf_nofollow_nonblock(dirfd: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
        // SAFETY: `dirfd` is a valid open directory fd and `name` is a valid
        // NUL-terminated C string; `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`
        // requires no mode argument and ensures FIFOs never block in `openat(2)`.
        let fd = unsafe {
            libc::openat(
                dirfd.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd >= 0` is a newly created file descriptor owned exclusively by us.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub(super) fn fstat_fd(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is a valid open file descriptor and `stat.as_mut_ptr()`
        // points to writable storage for `libc::stat`.
        let rc = unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `libc::fstat` returned 0, guaranteeing `stat` is initialized.
        Ok(unsafe { stat.assume_init() })
    }

    pub(super) fn fstatat_nofollow(dirfd: BorrowedFd<'_>, name: &CStr) -> io::Result<libc::stat> {
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `dirfd` is a valid open directory fd, `name` is a valid
        // NUL-terminated C string, and `stat.as_mut_ptr()` points to writable
        // storage for `libc::stat`.
        let rc =
            unsafe { libc::fstatat(dirfd.as_raw_fd(), name.as_ptr(), stat.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `libc::fstatat` returned 0, guaranteeing `stat` is initialized.
        Ok(unsafe { stat.assume_init() })
    }

    pub(super) fn readlinkat_bounded(
        dirfd: BorrowedFd<'_>,
        name: &CStr,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ReadlinkError> {
        let mut buf = vec![0u8; max_bytes.saturating_add(1)];
        // SAFETY: `dirfd` is a valid open directory fd, `name` is a valid
        // NUL-terminated C string, and `buf` is writable for `buf.len()` bytes.
        let n = unsafe {
            libc::readlinkat(dirfd.as_raw_fd(), name.as_ptr(), buf.as_mut_ptr().cast::<libc::c_char>(), buf.len())
        };
        if n < 0 {
            return Err(ReadlinkError::Io(io::Error::last_os_error()));
        }
        let len = n as usize;
        if len > max_bytes {
            return Err(ReadlinkError::TooLong);
        }
        buf.truncate(len);
        Ok(buf)
    }

    #[must_use]
    pub(super) const fn is_regular_mode(mode: libc::mode_t) -> bool {
        (mode & libc::S_IFMT) == libc::S_IFREG
    }

    #[must_use]
    pub(super) const fn is_symlink_mode(mode: libc::mode_t) -> bool {
        (mode & libc::S_IFMT) == libc::S_IFLNK
    }

    #[must_use]
    pub(super) fn stamp_from_stat(st: &libc::stat) -> super::StoreFileStamp {
        super::StoreFileStamp {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            size: u64::try_from(st.st_size).unwrap_or(0),
            mtime_sec: st.st_mtime as i64,
            mtime_nsec: st.st_mtime_nsec as i64,
            ctime_sec: st.st_ctime as i64,
            ctime_nsec: st.st_ctime_nsec as i64,
        }
    }
}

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

#[cfg(unix)]
#[derive(Debug)]
struct OpenedStoreRoot {
    canonical_str: String,
    dirfd: std::os::fd::OwnedFd,
}

#[derive(Debug)]
struct CachedStoreRoot {
    configured: String,
    #[cfg(unix)]
    opened: OnceLock<OpenedStoreRoot>,
    #[cfg(not(unix))]
    canonical: OnceLock<PathBuf>,
}

impl CachedStoreRoot {
    fn new(configured: String) -> Self {
        #[cfg(unix)]
        {
            let opened = OnceLock::new();
            if let Ok(Some(root)) = open_store_root_unix(&configured) {
                let _ = opened.set(root);
            }
            Self { configured, opened }
        }
        #[cfg(not(unix))]
        {
            let canonical = OnceLock::new();
            if let Ok(Some(path)) = canonicalize_existing_root(&configured) {
                let _ = canonical.set(path);
            }
            Self { configured, canonical }
        }
    }

    #[cfg(unix)]
    fn get_or_open(&self) -> Result<Option<&OpenedStoreRoot>, StoreIdError> {
        if let Some(opened) = self.opened.get() {
            return Ok(Some(opened));
        }
        let Some(opened) = open_store_root_unix(&self.configured)? else {
            return Ok(None);
        };
        let _ = self.opened.set(opened);
        Ok(self.opened.get())
    }

    #[cfg(not(unix))]
    fn get_or_canonical(&self) -> Result<Option<&PathBuf>, StoreIdError> {
        if let Some(canonical) = self.canonical.get() {
            return Ok(Some(canonical));
        }
        let Some(canonical) = canonicalize_existing_root(&self.configured)? else {
            return Ok(None);
        };
        let _ = self.canonical.set(canonical);
        Ok(self.canonical.get())
    }
}

#[cfg(unix)]
fn open_store_root_unix(root: &str) -> Result<Option<OpenedStoreRoot>, StoreIdError> {
    let canonical = match fs::canonicalize(root) {
        Ok(path) => path,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => {
            return Err(StoreIdError::Io {
                path: root.to_string(),
                detail: error.to_string(),
            });
        }
    };
    let canonical_str = canonical
        .to_str()
        .ok_or_else(|| StoreIdError::InvalidPath {
            path: root.to_string(),
            reason: "non-utf8-canonical-root",
        })?
        .trim_end_matches('/')
        .to_string();
    let dirfd = unix_openat::open_dir_root(&canonical).map_err(|error| StoreIdError::Io {
        path: root.to_string(),
        detail: error.to_string(),
    })?;
    let Some(dirfd) = dirfd else {
        return Ok(None);
    };
    Ok(Some(OpenedStoreRoot { canonical_str, dirfd }))
}

/// Thread-safe, bounded store-file `IDS` identity memoization cache.
///
/// Keyed by `(canonical_path, StoreFileStamp)` (including `ctime`) so repeated
/// lookups of immutable store headers skip file reads and BLAKE3 hashing while
/// GC + rebuild or inode reuse at the same path automatically invalidates stale
/// entries.
#[derive(Debug)]
pub struct StoreIdentityMemo {
    confinement: StoreRootConfinement,
    cached_roots: Vec<CachedStoreRoot>,
    max_file_bytes: u64,
    state: Mutex<StoreIdentityMemoState>,
}

impl StoreIdentityMemo {
    /// Create a memo cache with [`DEFAULT_MEMO_MAX_ENTRIES`] capacity and
    /// [`DEFAULT_MAX_STORE_ID_FILE_BYTES`] per-file hash cap.
    #[must_use]
    pub fn new(confinement: StoreRootConfinement) -> Self {
        Self::with_capacity(confinement, DEFAULT_MEMO_MAX_ENTRIES)
    }

    /// Create a memo cache with an explicit bounded entry capacity and
    /// [`DEFAULT_MAX_STORE_ID_FILE_BYTES`] per-file hash cap.
    #[must_use]
    pub fn with_capacity(confinement: StoreRootConfinement, max_entries: usize) -> Self {
        Self::with_capacity_and_max_file_bytes(confinement, max_entries, DEFAULT_MAX_STORE_ID_FILE_BYTES)
    }

    /// Create a memo cache with explicit entry capacity and per-file byte bound.
    #[must_use]
    pub fn with_capacity_and_max_file_bytes(
        confinement: StoreRootConfinement,
        max_entries: usize,
        max_file_bytes: u64,
    ) -> Self {
        let cached_roots = confinement.roots().iter().cloned().map(CachedStoreRoot::new).collect();
        Self {
            confinement,
            cached_roots,
            max_file_bytes,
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

    /// Maximum single-file byte size accepted by this memo cache.
    #[must_use]
    pub const fn max_file_bytes(&self) -> u64 {
        self.max_file_bytes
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
    /// - `Err(StoreIdError::InvalidPath | OutsideStoreRoot | SymlinkEscape | SymlinkLoop |
    ///   FileTooLarge)` if confinement or size bounds are violated — external files are NEVER
    ///   opened or hashed.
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

        #[cfg(unix)]
        {
            let Some(root_idx) = self.cached_roots.iter().position(|r| r.configured == matched_root) else {
                return Err(StoreIdError::OutsideStoreRoot {
                    path: path_str.to_string(),
                });
            };
            let Some((canonical_str, owned_fd, open_stamp)) =
                open_confined_regular_file_unix(&self.cached_roots, root_idx, matched_root, path_str)?
            else {
                return Ok(None);
            };
            if open_stamp.size > self.max_file_bytes {
                return Err(StoreIdError::FileTooLarge {
                    path: path_str.to_string(),
                    bytes: open_stamp.size,
                    max_bytes: self.max_file_bytes,
                });
            }
            if let Some(hit) = self.lock_state().lookup(&canonical_str, open_stamp) {
                return Ok(Some(hit));
            }
            // Cache miss: hash directly from the exact dirfd-opened OwnedFd!
            let file = File::from(owned_fd);
            let (identity, post_meta) = hash_open_file_streaming(file, path_str, self.max_file_bytes)?;
            let post_stamp = stamp_from_metadata(&post_meta);
            let stable_read = post_stamp == open_stamp;
            self.lock_state().record_miss(canonical_str, open_stamp, identity, stable_read);
            Ok(Some(identity))
        }

        #[cfg(not(unix))]
        {
            let Some((canonical_path, canonical_str, stat_meta)) =
                resolve_confined_regular_file_non_unix(&self.cached_roots, matched_root, path_str)?
            else {
                return Ok(None);
            };

            let stat_stamp = stamp_from_metadata(&stat_meta);
            if stat_stamp.size > self.max_file_bytes {
                return Err(StoreIdError::FileTooLarge {
                    path: path_str.to_string(),
                    bytes: stat_stamp.size,
                    max_bytes: self.max_file_bytes,
                });
            }
            if let Some(hit) = self.lock_state().lookup(&canonical_str, stat_stamp) {
                return Ok(Some(hit));
            }

            let Some((file, open_meta)) = open_regular_file_non_unix(&canonical_path, path_str)? else {
                return Ok(None);
            };
            let open_stamp = stamp_from_metadata(&open_meta);
            if open_stamp.size > self.max_file_bytes {
                return Err(StoreIdError::FileTooLarge {
                    path: path_str.to_string(),
                    bytes: open_stamp.size,
                    max_bytes: self.max_file_bytes,
                });
            }
            if open_stamp != stat_stamp
                && let Some(hit) = self.lock_state().lookup(&canonical_str, open_stamp)
            {
                return Ok(Some(hit));
            }

            let (identity, post_meta) = hash_open_file_streaming(file, path_str, self.max_file_bytes)?;
            let post_stamp = stamp_from_metadata(&post_meta);
            let stable_read = post_stamp == open_stamp;
            self.lock_state().record_miss(canonical_str, open_stamp, identity, stable_read);
            Ok(Some(identity))
        }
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

/// Check every recorded negative header lookup path in `log` via `fs::metadata`
/// (following leaf symlinks the same way a compiler `open(2)` does).
///
/// A pre-existing dangling symlink (`ENOENT`) is treated as absent rather than
/// causing false invalidation. Returns `Some(path)` for the first canonically
/// ordered previously-absent path that now resolves to an existing entry on
/// disk (or fails `stat(2)` with an unexpected non-missing error, failing
/// closed), indicating header-shadowing invalidation.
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
            hash_regular_file_on_disk_bounded(Path::new(path), memo.max_file_bytes())?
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
    match fs::metadata(path) {
        Ok(_) => true,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => false,
        // Fail closed on unexpected permission/I/O/loop errors so we never
        // falsely validate a cache entry when existence cannot be disproven.
        Err(_) => true,
    }
}

/// Dirfd-anchored `openat(2)` traversal strictly confined to `cached_roots`.
///
/// Every intermediate directory is opened via
/// `openat(dirfd, comp, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` and
/// tracked on an explicit `OwnedFd` stack so `..` inside intra-store symlinks
/// pops back to the previously traversed parent fd without ever issuing
/// `openat("..")`. The final leaf is opened via
/// `openat(parent_fd, leaf, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)` so
/// swapped symlinks and FIFOs can never escape confinement or hang a worker.
#[cfg(unix)]
fn open_confined_regular_file_unix(
    cached_roots: &[CachedStoreRoot],
    initial_root_idx: usize,
    initial_root: &str,
    path_str: &str,
) -> Result<Option<(String, std::os::fd::OwnedFd, StoreFileStamp)>, StoreIdError> {
    use std::ffi::CString;
    use std::os::fd::AsFd as _;
    use std::os::fd::OwnedFd;

    let Some(mut current_root) = cached_roots[initial_root_idx].get_or_open()? else {
        return Ok(None);
    };
    let mut dir_stack: Vec<(String, OwnedFd)> = Vec::new();

    let relative_tail =
        path_str.strip_prefix(initial_root).and_then(|rest| rest.strip_prefix('/')).ok_or_else(|| {
            StoreIdError::OutsideStoreRoot {
                path: path_str.to_string(),
            }
        })?;
    let mut pending: VecDeque<String> = relative_tail.split('/').map(ToString::to_string).collect();
    let mut symlink_hops = 0_usize;
    let mut total_steps = 0_usize;
    let mut must_be_dir = false;

    while let Some(segment) = pending.pop_front() {
        total_steps = total_steps.saturating_add(1);
        if total_steps > MAX_TRAVERSAL_STEPS {
            return Err(StoreIdError::SymlinkLoop {
                path: path_str.to_string(),
                max_hops: MAX_SYMLINK_HOPS,
            });
        }
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if dir_stack.pop().is_none() {
                return Err(StoreIdError::SymlinkEscape {
                    path: path_str.to_string(),
                    resolved: format!("{}/..", current_root.canonical_str),
                });
            }
            continue;
        }

        let c_segment = CString::new(segment.as_str()).map_err(|_| StoreIdError::InvalidPath {
            path: path_str.to_string(),
            reason: "nul-byte",
        })?;
        let cur_dirfd = dir_stack.last().map_or_else(|| current_root.dirfd.as_fd(), |(_, fd)| fd.as_fd());
        let is_leaf = pending.is_empty() && !must_be_dir;

        if !is_leaf {
            match unix_openat::openat_dir_nofollow(cur_dirfd, &c_segment) {
                Ok(child_dirfd) => {
                    if dir_stack.len() >= MAX_DIR_DEPTH {
                        return Err(StoreIdError::InvalidPath {
                            path: path_str.to_string(),
                            reason: "path-too-deep",
                        });
                    }
                    dir_stack.push((segment, child_dirfd));
                    continue;
                }
                Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {
                    return Ok(None);
                }
                Err(error) if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                    // On Linux/POSIX, `openat(..., O_DIRECTORY | O_NOFOLLOW)`
                    // returns ELOOP or ENOTDIR when `segment` is a symlink, or
                    // ENOTDIR when `segment` is a non-directory entry.
                    let st = match unix_openat::fstatat_nofollow(cur_dirfd, &c_segment) {
                        Ok(st) => st,
                        Err(stat_err) if matches!(stat_err.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {
                            return Ok(None);
                        }
                        Err(stat_err) => {
                            return Err(StoreIdError::Io {
                                path: path_str.to_string(),
                                detail: stat_err.to_string(),
                            });
                        }
                    };
                    if !unix_openat::is_symlink_mode(st.st_mode) {
                        return Ok(None);
                    }
                    // Fall through to symlink resolution below.
                }
                Err(error) => {
                    return Err(StoreIdError::Io {
                        path: path_str.to_string(),
                        detail: error.to_string(),
                    });
                }
            }
        } else {
            match unix_openat::openat_leaf_nofollow_nonblock(cur_dirfd, &c_segment) {
                Ok(leaf_fd) => {
                    let st = unix_openat::fstat_fd(leaf_fd.as_fd()).map_err(|error| StoreIdError::Io {
                        path: path_str.to_string(),
                        detail: error.to_string(),
                    })?;
                    if !unix_openat::is_regular_mode(st.st_mode) {
                        return Ok(None);
                    }
                    let canonical_str = build_canonical_path(&current_root.canonical_str, &dir_stack, &segment);
                    let stamp = unix_openat::stamp_from_stat(&st);
                    return Ok(Some((canonical_str, leaf_fd, stamp)));
                }
                Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {
                    return Ok(None);
                }
                Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                    // Leaf is a symlink; fall through to confined readlinkat resolution.
                }
                Err(error) if matches!(error.raw_os_error(), Some(libc::ENXIO | libc::EOPNOTSUPP)) => {
                    // Unix domain sockets and unattached devices return ENXIO/EOPNOTSUPP
                    // on open(2); verify via fstatat(AT_SYMLINK_NOFOLLOW) and return Ok(None)
                    // for non-regular entries.
                    let st = match unix_openat::fstatat_nofollow(cur_dirfd, &c_segment) {
                        Ok(st) => st,
                        Err(stat_err) if matches!(stat_err.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {
                            return Ok(None);
                        }
                        Err(stat_err) => {
                            return Err(StoreIdError::Io {
                                path: path_str.to_string(),
                                detail: stat_err.to_string(),
                            });
                        }
                    };
                    if unix_openat::is_symlink_mode(st.st_mode) {
                        // Concurrent swap to symlink; resolve it safely below.
                    } else if !unix_openat::is_regular_mode(st.st_mode) {
                        return Ok(None);
                    } else {
                        return Err(StoreIdError::Io {
                            path: path_str.to_string(),
                            detail: error.to_string(),
                        });
                    }
                }
                Err(error) => {
                    return Err(StoreIdError::Io {
                        path: path_str.to_string(),
                        detail: error.to_string(),
                    });
                }
            }
        }

        // Resolve symlink anchored at `cur_dirfd` without ever touching paths outside root.
        symlink_hops = symlink_hops.saturating_add(1);
        if symlink_hops > MAX_SYMLINK_HOPS {
            return Err(StoreIdError::SymlinkLoop {
                path: path_str.to_string(),
                max_hops: MAX_SYMLINK_HOPS,
            });
        }
        let target_bytes = match unix_openat::readlinkat_bounded(cur_dirfd, &c_segment, MAX_PATH_BYTES) {
            Ok(bytes) => bytes,
            Err(unix_openat::ReadlinkError::TooLong) => {
                return Err(StoreIdError::InvalidPath {
                    path: path_str.to_string(),
                    reason: "symlink-target-too-long",
                });
            }
            Err(unix_openat::ReadlinkError::Io(error)) if error.raw_os_error() == Some(libc::ENOENT) => {
                return Ok(None);
            }
            Err(unix_openat::ReadlinkError::Io(error)) if error.raw_os_error() == Some(libc::EINVAL) => {
                // Entry was concurrently swapped from a symlink to a non-symlink;
                // fail closed rather than racing.
                return Err(StoreIdError::SymlinkEscape {
                    path: path_str.to_string(),
                    resolved: build_canonical_path(&current_root.canonical_str, &dir_stack, &segment),
                });
            }
            Err(unix_openat::ReadlinkError::Io(error)) => {
                return Err(StoreIdError::Io {
                    path: path_str.to_string(),
                    detail: error.to_string(),
                });
            }
        };
        let target_str = std::str::from_utf8(&target_bytes).map_err(|_| StoreIdError::InvalidPath {
            path: path_str.to_string(),
            reason: "non-utf8-symlink-target",
        })?;
        if target_str.is_empty() || target_str.as_bytes().contains(&0) {
            return Err(StoreIdError::InvalidPath {
                path: path_str.to_string(),
                reason: "invalid-symlink-target",
            });
        }
        if target_str.ends_with('/') && pending.is_empty() {
            must_be_dir = true;
        }
        if target_str.starts_with('/') {
            let Some((matched_idx, tail)) = match_allowed_root_for_symlink_unix(cached_roots, target_str)? else {
                return Err(StoreIdError::SymlinkEscape {
                    path: path_str.to_string(),
                    resolved: target_str.to_string(),
                });
            };
            let Some(next_root) = cached_roots[matched_idx].get_or_open()? else {
                return Ok(None);
            };
            current_root = next_root;
            dir_stack.clear();
            if !tail.is_empty() {
                prepend_segments(&mut pending, tail);
            }
        } else {
            prepend_segments(&mut pending, target_str);
        }
        if pending.len() > MAX_TRAVERSAL_STEPS {
            return Err(StoreIdError::SymlinkLoop {
                path: path_str.to_string(),
                max_hops: MAX_SYMLINK_HOPS,
            });
        }
    }

    // Reached end of pending queue without opening a leaf regular file (e.g.
    // symlink pointed to bare root or an intra-store directory).
    if dir_stack.is_empty() {
        return Err(StoreIdError::SymlinkEscape {
            path: path_str.to_string(),
            resolved: current_root.canonical_str.clone(),
        });
    }
    Ok(None)
}

#[cfg(unix)]
fn build_canonical_path(root_canonical: &str, dir_stack: &[(String, std::os::fd::OwnedFd)], leaf: &str) -> String {
    let capacity =
        root_canonical.len() + dir_stack.iter().map(|(seg, _)| 1 + seg.len()).sum::<usize>() + 1 + leaf.len();
    let mut out = String::with_capacity(capacity);
    out.push_str(root_canonical);
    for (seg, _) in dir_stack {
        out.push('/');
        out.push_str(seg);
    }
    out.push('/');
    out.push_str(leaf);
    out
}

/// Match an absolute symlink target against cached store roots (checking both
/// configured prefixes and their cached canonicalized on-disk paths, preferring
/// the longest matching prefix).
#[cfg(unix)]
fn match_allowed_root_for_symlink_unix<'a>(
    cached_roots: &[CachedStoreRoot],
    target_str: &'a str,
) -> Result<Option<(usize, &'a str)>, StoreIdError> {
    let mut best: Option<(usize, usize, &'a str)> = None;
    for (idx, slot) in cached_roots.iter().enumerate() {
        let opened = slot.get_or_open()?;
        let canonical_str = opened.map(|root| root.canonical_str.as_str());
        let candidates = [Some(slot.configured.as_str()), canonical_str];
        for candidate in candidates.into_iter().flatten() {
            if let Some(tail) = strip_root_prefix(target_str, candidate) {
                let prefix_len = candidate.len();
                let replace = best.as_ref().is_none_or(|(best_len, _, _)| prefix_len > *best_len);
                if replace {
                    best = Some((prefix_len, idx, tail));
                }
            }
        }
    }
    Ok(best.map(|(_, idx, tail)| (idx, tail)))
}

#[cfg(not(unix))]
fn resolve_confined_regular_file_non_unix(
    cached_roots: &[CachedStoreRoot],
    initial_root: &str,
    path_str: &str,
) -> Result<Option<(PathBuf, String, fs::Metadata)>, StoreIdError> {
    let Some(root_slot) = cached_roots.iter().find(|r| r.configured == initial_root) else {
        return Err(StoreIdError::OutsideStoreRoot {
            path: path_str.to_string(),
        });
    };
    let Some(mut current_root) = root_slot.get_or_canonical()?.cloned() else {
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
                let Some((matched_canonical_root, tail)) =
                    match_allowed_root_for_symlink_non_unix(cached_roots, target_str)?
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

#[cfg(not(unix))]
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

#[cfg(not(unix))]
fn match_allowed_root_for_symlink_non_unix<'a>(
    cached_roots: &[CachedStoreRoot],
    target_str: &'a str,
) -> Result<Option<(PathBuf, &'a str)>, StoreIdError> {
    let mut best: Option<(usize, PathBuf, &'a str)> = None;
    for slot in cached_roots {
        let Some(canonical_root) = slot.get_or_canonical()? else {
            continue;
        };
        let canonical_str = canonical_root.to_str().map(ToString::to_string);
        let candidates = [Some(slot.configured.as_str()), canonical_str.as_deref()];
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

#[cfg(not(unix))]
fn open_regular_file_non_unix(path: &Path, original_path: &str) -> Result<Option<(File, fs::Metadata)>, StoreIdError> {
    let file = match OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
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

/// Hash a non-store regular file on disk with `DEFAULT_MAX_STORE_ID_FILE_BYTES`
/// cap, opening with `O_NONBLOCK` on Unix and verifying `fstat` `is_file()` so
/// FIFOs never block and non-regular files return `Ok(None)`.
pub fn hash_regular_file_on_disk(path: &Path) -> Result<Option<StoreFileIdentity>, StoreIdError> {
    hash_regular_file_on_disk_bounded(path, DEFAULT_MAX_STORE_ID_FILE_BYTES)
}

/// Hash a non-store regular file on disk with an explicit `max_bytes` cap,
/// opening with `O_NONBLOCK | O_CLOEXEC` on Unix and verifying `fstat`
/// `is_file()` on the opened descriptor.
pub fn hash_regular_file_on_disk_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<StoreFileIdentity>, StoreIdError> {
    let path_str = path.display().to_string();
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        #[cfg(unix)]
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENXIO | libc::EOPNOTSUPP)) => {
            match fs::metadata(path) {
                Ok(meta) if !meta.file_type().is_file() => return Ok(None),
                Err(meta_err) if matches!(meta_err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                    return Ok(None);
                }
                _ => {
                    return Err(StoreIdError::Io {
                        path: path_str,
                        detail: error.to_string(),
                    });
                }
            }
        }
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
    if open_meta.len() > max_bytes {
        return Err(StoreIdError::FileTooLarge {
            path: path_str,
            bytes: open_meta.len(),
            max_bytes,
        });
    }
    let (identity, _) = hash_open_file_streaming(file, &path_str, max_bytes)?;
    Ok(Some(identity))
}

fn hash_open_file_streaming(
    mut file: File,
    path_for_error: &str,
    max_bytes: u64,
) -> Result<(StoreFileIdentity, fs::Metadata), StoreIdError> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; HASH_READ_BUFFER_BYTES];
    let mut total_bytes = 0_u64;
    loop {
        let bytes_read = match file.read(&mut buffer) {
            Ok(n) => n,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(StoreIdError::Io {
                    path: path_for_error.to_string(),
                    detail: error.to_string(),
                });
            }
        };
        if bytes_read == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(bytes_read as u64);
        if total_bytes > max_bytes {
            return Err(StoreIdError::FileTooLarge {
                path: path_for_error.to_string(),
                bytes: total_bytes,
                max_bytes,
            });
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
        ctime_sec: metadata.ctime(),
        ctime_nsec: metadata.ctime_nsec(),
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
        ctime_sec: 0,
        ctime_nsec: 0,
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

    #[test]
    fn unit_memo_and_bounded_hasher_enforce_max_file_bytes() {
        let dir = TempDir::new().expect("tempdir");
        let store = dir.path().join("store");
        fs::create_dir_all(&store).expect("create store");
        let file_path = store.join("too_big.h");
        fs::write(&file_path, vec![b'x'; 256]).expect("write file");

        let confinement = StoreRootConfinement::new([store.to_str().expect("utf8")]).expect("confinement");
        let memo = StoreIdentityMemo::with_capacity_and_max_file_bytes(confinement, 16, 128);
        assert!(matches!(
            memo.identity_of(&file_path),
            Err(StoreIdError::FileTooLarge {
                bytes: 256,
                max_bytes: 128,
                ..
            })
        ));
        assert!(matches!(
            hash_regular_file_on_disk_bounded(&file_path, 128),
            Err(StoreIdError::FileTooLarge {
                bytes: 256,
                max_bytes: 128,
                ..
            })
        ));
    }
}
