#![forbid(unsafe_code)]

//! Incremental BLAKE3 Merkle-Directory tree cache for `mantled` and monorepo action keys.
//!
//! Instead of re-walking and re-hashing an entire repository on every edit, [`MerkleDirCache`]
//! maintains per-file BLAKE3 leaf digests plus per-directory Merkle chaining values (CVs).
//!
//! - [`MerkleDirCache::build`] performs a deterministic full walk of a root directory,
//!   computing leaf BLAKE3 hashes for regular files, target-path hashes for symlinks, and
//!   sorted directory CVs using `blake3::Hasher::new_derive_key("mantle.v1.merkle-dir.v1")`.
//! - [`MerkleDirCache::invalidate_paths`] accepts absolute or root-relative paths reported by
//!   `inotify` (or another file watcher), re-stats and re-hashes **only** the affected paths,
//!   and recomputes **only** the `O(depth)` ancestor directory CVs up to root.
//! - [`MerkleDirCache::dir_digest`] provides O(1) subtree digest lookups for individual crates
//!   or packages without touching sibling subtrees.
//! - [`MerkleDirCache::refresh_stat_scan`] provides a fallback stat-based scan that skips
//!   reading files whose `(ino, len, mtime_sec, mtime_nsec, mode)` metadata is unchanged.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

/// Domain-separation context passed to [`blake3::Hasher::new_derive_key`] for directory CVs.
pub const MERKLE_DIR_DERIVE_CONTEXT: &str = "mantle.v1.merkle-dir.v1";

/// Domain-separation context passed to [`blake3::Hasher::new_derive_key`] for symlink targets.
pub const MERKLE_SYMLINK_DERIVE_CONTEXT: &str = "mantle.v1.merkle-symlink.v1";

/// Default top-level / nested entry names ignored during walks and invalidations.
pub const DEFAULT_IGNORED_NAMES: &[&str] = &[".git", "target"];

const KIND_TAG_FILE: u8 = b'F';
const KIND_TAG_DIR: u8 = b'D';
const KIND_TAG_SYMLINK: u8 = b'L';

const CANONICAL_FILE_MODE_REGULAR: u32 = 0o100_644;
const CANONICAL_FILE_MODE_EXEC: u32 = 0o100_755;
const CANONICAL_DIR_MODE: u32 = 0o040_755;
const CANONICAL_SYMLINK_MODE: u32 = 0o120_000;

const FILE_READ_BUFFER_BYTES: usize = 64 * 1024;

/// Cached filesystem metadata and BLAKE3 content digest for a single regular file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedFileStat {
    pub len: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub mode: u32,
    pub ino: u64,
    pub blake3: [u8; 32],
}

/// Summary metrics returned by [`MerkleDirCache::build`], [`MerkleDirCache::invalidate_paths`],
/// and [`MerkleDirCache::refresh_stat_scan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncrementalUpdateStats {
    pub files_rehashed: usize,
    pub dirs_recomputed: usize,
    pub stat_cache_hits: usize,
    pub total_files: usize,
    pub root_digest: [u8; 32],
    pub elapsed_us: u64,
}

/// Cached symlink metadata and domain-separated BLAKE3 hash of its target path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedSymlinkStat {
    mtime_sec: i64,
    mtime_nsec: u32,
    mode: u32,
    ino: u64,
    target_blake3: [u8; 32],
}

/// One entry inside a cached directory node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum DirChild {
    File(CachedFileStat),
    Directory { mode: u32, digest: [u8; 32] },
    Symlink(CachedSymlinkStat),
}

/// Cached directory node holding sorted child entries and its derived BLAKE3 CV.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DirNode {
    entries: BTreeMap<String, DirChild>,
    digest: [u8; 32],
}

/// Live incremental BLAKE3 Merkle-Directory tree cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleDirCache {
    root: PathBuf,
    ignored_names: BTreeSet<String>,
    dirs: HashMap<PathBuf, DirNode>,
    total_files: usize,
}

#[derive(Debug, Clone, Copy)]
struct RawStat {
    len: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    mode: u32,
    ino: u64,
}

impl MerkleDirCache {
    /// Build a fresh Merkle-Directory cache by walking `root` deterministically,
    /// skipping [`DEFAULT_IGNORED_NAMES`] (`.git`, `target`).
    pub fn build(root: &Path) -> Result<(Self, IncrementalUpdateStats), RunError> {
        let ignores = DEFAULT_IGNORED_NAMES.iter().map(|name| (*name).to_owned());
        Self::build_with_ignores(root, ignores)
    }

    /// Build a fresh Merkle-Directory cache with an explicit set of ignored path component names.
    pub fn build_with_ignores(
        root: &Path,
        ignored_names: impl IntoIterator<Item = String>,
    ) -> Result<(Self, IncrementalUpdateStats), RunError> {
        let start = Instant::now();
        let meta = fs::symlink_metadata(root).map_err(|err| {
            RunError::Internal(format!(
                "failed to stat merkle root {}: {err}",
                root.display()
            ))
        })?;
        if !meta.is_dir() {
            return Err(RunError::Internal(format!(
                "merkle root is not a directory: {}",
                root.display()
            )));
        }

        let mut cache = Self {
            root: root.to_path_buf(),
            ignored_names: ignored_names.into_iter().collect(),
            dirs: HashMap::new(),
            total_files: 0,
        };

        let mut files_rehashed = 0usize;
        let mut dirs_recomputed = 0usize;
        let mut read_buf = vec![0u8; FILE_READ_BUFFER_BYTES];

        cache.scan_subtree_cold(
            Path::new(""),
            &mut read_buf,
            &mut files_rehashed,
            &mut dirs_recomputed,
        )?;

        let root_digest = cache.root_digest();
        let stats = IncrementalUpdateStats {
            files_rehashed,
            dirs_recomputed,
            stat_cache_hits: 0,
            total_files: cache.total_files,
            root_digest,
            elapsed_us: elapsed_micros(start),
        };
        Ok((cache, stats))
    }

    /// Root directory tracked by this cache.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Total number of tracked regular files across the tree.
    pub fn total_files(&self) -> usize {
        self.total_files
    }

    /// Total number of tracked directories (including the root directory).
    pub fn dir_count(&self) -> usize {
        self.dirs.len()
    }

    /// Current root Merkle-Directory BLAKE3 chaining value.
    pub fn root_digest(&self) -> [u8; 32] {
        self.dirs
            .get(Path::new(""))
            .map_or_else(|| compute_dir_digest(&BTreeMap::new()), |node| node.digest)
    }

    /// Lowercase 64-character hex encoding of [`Self::root_digest`].
    pub fn root_digest_hex(&self) -> String {
        blake3::Hash::from_bytes(self.root_digest())
            .to_hex()
            .to_string()
    }

    /// O(1) lookup of the cached Merkle-Directory CV for a root-relative (or absolute under root)
    /// directory path. Pass `Path::new("")` or `Path::new(".")` for the root directory.
    pub fn dir_digest(&self, rel_dir: &Path) -> Option<[u8; 32]> {
        let normalized = self.normalize_rel_path(rel_dir)?;
        self.dirs.get(&normalized).map(|node| node.digest)
    }

    /// O(1) lookup of cached file stat and BLAKE3 digest for a root-relative (or absolute under
    /// root) regular file path.
    pub fn file_stat(&self, rel_file: &Path) -> Option<&CachedFileStat> {
        let normalized = self.normalize_rel_path(rel_file)?;
        let (parent, name) = split_parent_and_name(&normalized)?;
        match self.dirs.get(parent)?.entries.get(name)? {
            DirChild::File(stat) => Some(stat),
            DirChild::Directory { .. } | DirChild::Symlink(_) => None,
        }
    }

    /// Incrementally update the cache for a set of changed paths (absolute or root-relative),
    /// such as events reported by `inotify`.
    ///
    /// Re-stats and re-hashes only the affected paths and recomputes only the `O(depth)` ancestor
    /// directory CVs up to root, never touching unaffected sibling files or directories.
    pub fn invalidate_paths(
        &mut self,
        changed_paths: &[PathBuf],
    ) -> Result<IncrementalUpdateStats, RunError> {
        let start = Instant::now();

        // Zero-allocation fast path for the common 1-file `inotify` edit case:
        // avoids allocating a 64 KiB heap read buffer, HashSets, and BTreeMaps.
        if let [single] = changed_paths
            && let Some(rel) = self.normalize_rel_path(single)
            && !rel.as_os_str().is_empty()
            && !self.is_ignored_rel_path(&rel)
            && let Some((parent_rel, name_str)) = split_parent_and_name(&rel)
            && self.dirs.contains_key(parent_rel)
        {
            let abs = self.abs_path(&rel);
            if let Ok(meta) = fs::symlink_metadata(&abs)
                && meta.file_type().is_file()
            {
                let raw = extract_raw_stat(&meta);
                let blake3 = hash_file_fast_adaptive(&abs, raw.len)?;
                let mut dirs_recomputed = 0usize;
                let parent_buf = parent_rel.to_path_buf();
                let new_child = DirChild::File(CachedFileStat {
                    len: raw.len,
                    mtime_sec: raw.mtime_sec,
                    mtime_nsec: raw.mtime_nsec,
                    mode: raw.mode,
                    ino: raw.ino,
                    blake3,
                });
                let prev = self
                    .dirs
                    .get_mut(&parent_buf)
                    .and_then(|node| node.entries.insert(name_str.to_owned(), new_child));
                match prev {
                    Some(DirChild::File(_)) => {}
                    Some(DirChild::Directory { .. }) => {
                        self.purge_dir_subtree(&rel);
                        self.total_files += 1;
                    }
                    Some(DirChild::Symlink(_)) | None => {
                        self.total_files += 1;
                    }
                }
                // Walk directly up the ancestor chain recomputing O(depth) directory CVs.
                let mut cur_dir = parent_buf;
                while let Some(node) = self.dirs.get_mut(&cur_dir) {
                    let new_digest = compute_dir_digest(&node.entries);
                    node.digest = new_digest;
                    dirs_recomputed += 1;
                    let Some((anc_parent, child_name)) = split_parent_and_name(&cur_dir) else {
                        break;
                    };
                    let anc_parent_buf = anc_parent.to_path_buf();
                    let child_name_owned = child_name.to_owned();
                    let mut changed_parent = false;
                    if let Some(parent_node) = self.dirs.get_mut(&anc_parent_buf)
                        && let Some(DirChild::Directory { digest, .. }) =
                            parent_node.entries.get_mut(&child_name_owned)
                        && *digest != new_digest
                    {
                        *digest = new_digest;
                        changed_parent = true;
                    }
                    if !changed_parent {
                        break;
                    }
                    cur_dir = anc_parent_buf;
                }
                let root_digest = self.root_digest();
                return Ok(IncrementalUpdateStats {
                    files_rehashed: 1,
                    dirs_recomputed,
                    stat_cache_hits: 0,
                    total_files: self.total_files,
                    root_digest,
                    elapsed_us: elapsed_micros(start),
                });
            }
        }

        let mut normalized_paths: Vec<PathBuf> = Vec::with_capacity(changed_paths.len());
        let mut seen = HashSet::with_capacity(changed_paths.len());

        for raw_path in changed_paths {
            let Some(rel) = self.normalize_rel_path(raw_path) else {
                continue;
            };
            if self.is_ignored_rel_path(&rel) {
                continue;
            }
            if seen.insert(rel.clone()) {
                normalized_paths.push(rel);
            }
        }

        // Process shallower paths before deeper paths so directory deletions/creations settle
        // before any child events reported in the same batch.
        normalized_paths.sort_by(|a, b| path_depth(a).cmp(&path_depth(b)).then_with(|| a.cmp(b)));

        let mut files_rehashed = 0usize;
        let mut dirs_recomputed = 0usize;
        let mut stat_cache_hits = 0usize;
        let mut dirty_by_depth: BTreeMap<usize, BTreeSet<PathBuf>> = BTreeMap::new();
        let mut processed_in_batch: HashSet<PathBuf> = HashSet::new();
        let mut read_buf = vec![0u8; FILE_READ_BUFFER_BYTES];

        for rel in normalized_paths {
            if processed_in_batch.contains(&rel) {
                continue;
            }
            self.apply_single_invalidation(
                &rel,
                &mut read_buf,
                &mut dirty_by_depth,
                &mut processed_in_batch,
                &mut files_rehashed,
                &mut dirs_recomputed,
                &mut stat_cache_hits,
            )?;
        }

        self.recompute_dirty_ancestors(&mut dirty_by_depth, &mut dirs_recomputed);

        let root_digest = self.root_digest();
        Ok(IncrementalUpdateStats {
            files_rehashed,
            dirs_recomputed,
            stat_cache_hits,
            total_files: self.total_files,
            root_digest,
            elapsed_us: elapsed_micros(start),
        })
    }

    /// Fallback full stat walk that skips reading files whose `(ino, len, mtime_sec, mtime_nsec,
    /// mode)` metadata is unchanged and skips recomputing directory CVs whose entries are
    /// unchanged.
    pub fn refresh_stat_scan(&mut self) -> Result<IncrementalUpdateStats, RunError> {
        let start = Instant::now();
        let meta = fs::symlink_metadata(&self.root).map_err(|err| {
            RunError::Internal(format!(
                "failed to stat merkle root {}: {err}",
                self.root.display()
            ))
        })?;
        if !meta.is_dir() {
            return Err(RunError::Internal(format!(
                "merkle root is not a directory: {}",
                self.root.display()
            )));
        }

        let old_dirs = std::mem::take(&mut self.dirs);
        self.total_files = 0;

        let mut files_rehashed = 0usize;
        let mut dirs_recomputed = 0usize;
        let mut stat_cache_hits = 0usize;
        let mut read_buf = vec![0u8; FILE_READ_BUFFER_BYTES];

        self.scan_subtree_with_stat_cache(
            Path::new(""),
            &old_dirs,
            &mut read_buf,
            &mut files_rehashed,
            &mut dirs_recomputed,
            &mut stat_cache_hits,
        )?;

        let root_digest = self.root_digest();
        Ok(IncrementalUpdateStats {
            files_rehashed,
            dirs_recomputed,
            stat_cache_hits,
            total_files: self.total_files,
            root_digest,
            elapsed_us: elapsed_micros(start),
        })
    }

    /// Normalize an absolute or root-relative path to a clean relative `PathBuf` inside `self.root`.
    /// Returns `None` if the path escapes `self.root`.
    fn normalize_rel_path(&self, input: &Path) -> Option<PathBuf> {
        let stripped: PathBuf = if input.is_absolute() {
            if let Ok(rel) = input.strip_prefix(&self.root) {
                rel.to_path_buf()
            } else {
                let canonical_root = fs::canonicalize(&self.root).ok()?;
                if let Ok(rel) = input.strip_prefix(&canonical_root) {
                    rel.to_path_buf()
                } else {
                    let canonical_input = canonicalize_best_effort(input)?;
                    canonical_input.strip_prefix(&canonical_root).ok()?.to_path_buf()
                }
            }
        } else {
            input.to_path_buf()
        };

        let mut normalized = PathBuf::new();
        for comp in stripped.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(part) => normalized.push(part),
                Component::ParentDir => {
                    if !normalized.pop() {
                        return None;
                    }
                }
                Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        Some(normalized)
    }

    fn is_ignored_name(&self, name: &str) -> bool {
        self.ignored_names.contains(name)
    }

    fn is_ignored_rel_path(&self, rel: &Path) -> bool {
        for comp in rel.components() {
            if let Component::Normal(os_name) = comp
                && let Some(name) = os_name.to_str()
                && self.is_ignored_name(name)
            {
                return true;
            }
        }
        false
    }

    fn abs_path(&self, rel: &Path) -> PathBuf {
        if rel.as_os_str().is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel)
        }
    }

    fn scan_subtree_cold(
        &mut self,
        rel_dir: &Path,
        read_buf: &mut [u8],
        files_rehashed: &mut usize,
        dirs_recomputed: &mut usize,
    ) -> Result<[u8; 32], RunError> {
        let abs_dir = self.abs_path(rel_dir);
        let read_dir = fs::read_dir(&abs_dir).map_err(|err| {
            RunError::Internal(format!(
                "failed to read directory {}: {err}",
                abs_dir.display()
            ))
        })?;

        let mut entries: BTreeMap<String, DirChild> = BTreeMap::new();
        for entry_res in read_dir {
            let entry = entry_res.map_err(|err| {
                RunError::Internal(format!(
                    "failed to iterate directory {}: {err}",
                    abs_dir.display()
                ))
            })?;
            let os_name = entry.file_name();
            let name = os_name.to_str().ok_or_else(|| {
                RunError::Internal(format!(
                    "non-UTF-8 directory entry under {}",
                    abs_dir.display()
                ))
            })?;
            if self.is_ignored_name(name) {
                continue;
            }

            let child_rel = join_rel(rel_dir, name);
            let child_abs = abs_dir.join(name);
            let meta = fs::symlink_metadata(&child_abs).map_err(|err| {
                RunError::Internal(format!(
                    "failed to stat {}: {err}",
                    child_abs.display()
                ))
            })?;
            let file_type = meta.file_type();
            let raw = extract_raw_stat(&meta);

            if file_type.is_symlink() {
                let target_blake3 = hash_symlink_target(&child_abs)?;
                entries.insert(
                    name.to_owned(),
                    DirChild::Symlink(CachedSymlinkStat {
                        mtime_sec: raw.mtime_sec,
                        mtime_nsec: raw.mtime_nsec,
                        mode: raw.mode,
                        ino: raw.ino,
                        target_blake3,
                    }),
                );
            } else if file_type.is_dir() {
                let child_digest = self.scan_subtree_cold(
                    &child_rel,
                    read_buf,
                    files_rehashed,
                    dirs_recomputed,
                )?;
                entries.insert(
                    name.to_owned(),
                    DirChild::Directory {
                        mode: raw.mode,
                        digest: child_digest,
                    },
                );
            } else if file_type.is_file() {
                let blake3 = hash_file_contents(&child_abs, read_buf)?;
                *files_rehashed += 1;
                self.total_files += 1;
                entries.insert(
                    name.to_owned(),
                    DirChild::File(CachedFileStat {
                        len: raw.len,
                        mtime_sec: raw.mtime_sec,
                        mtime_nsec: raw.mtime_nsec,
                        mode: raw.mode,
                        ino: raw.ino,
                        blake3,
                    }),
                );
            }
        }

        let digest = compute_dir_digest(&entries);
        *dirs_recomputed += 1;
        self.dirs
            .insert(rel_dir.to_path_buf(), DirNode { entries, digest });
        Ok(digest)
    }

    fn scan_subtree_with_stat_cache(
        &mut self,
        rel_dir: &Path,
        old_dirs: &HashMap<PathBuf, DirNode>,
        read_buf: &mut [u8],
        files_rehashed: &mut usize,
        dirs_recomputed: &mut usize,
        stat_cache_hits: &mut usize,
    ) -> Result<[u8; 32], RunError> {
        let abs_dir = self.abs_path(rel_dir);
        let read_dir = fs::read_dir(&abs_dir).map_err(|err| {
            RunError::Internal(format!(
                "failed to read directory {}: {err}",
                abs_dir.display()
            ))
        })?;

        let old_node = old_dirs.get(rel_dir);
        let mut entries: BTreeMap<String, DirChild> = BTreeMap::new();
        let mut any_entry_changed = old_node.is_none();

        for entry_res in read_dir {
            let entry = entry_res.map_err(|err| {
                RunError::Internal(format!(
                    "failed to iterate directory {}: {err}",
                    abs_dir.display()
                ))
            })?;
            let os_name = entry.file_name();
            let name = os_name.to_str().ok_or_else(|| {
                RunError::Internal(format!(
                    "non-UTF-8 directory entry under {}",
                    abs_dir.display()
                ))
            })?;
            if self.is_ignored_name(name) {
                continue;
            }

            let child_rel = join_rel(rel_dir, name);
            let child_abs = abs_dir.join(name);
            let meta = fs::symlink_metadata(&child_abs).map_err(|err| {
                RunError::Internal(format!(
                    "failed to stat {}: {err}",
                    child_abs.display()
                ))
            })?;
            let file_type = meta.file_type();
            let raw = extract_raw_stat(&meta);
            let prev_child = old_node.and_then(|node| node.entries.get(name));

            if file_type.is_symlink() {
                let next_symlink = match prev_child {
                    Some(DirChild::Symlink(prev))
                        if prev.ino == raw.ino
                            && prev.mtime_sec == raw.mtime_sec
                            && prev.mtime_nsec == raw.mtime_nsec
                            && prev.mode == raw.mode =>
                    {
                        *stat_cache_hits += 1;
                        prev.clone()
                    }
                    _ => {
                        any_entry_changed = true;
                        let target_blake3 = hash_symlink_target(&child_abs)?;
                        CachedSymlinkStat {
                            mtime_sec: raw.mtime_sec,
                            mtime_nsec: raw.mtime_nsec,
                            mode: raw.mode,
                            ino: raw.ino,
                            target_blake3,
                        }
                    }
                };
                entries.insert(name.to_owned(), DirChild::Symlink(next_symlink));
            } else if file_type.is_dir() {
                let child_digest = self.scan_subtree_with_stat_cache(
                    &child_rel,
                    old_dirs,
                    read_buf,
                    files_rehashed,
                    dirs_recomputed,
                    stat_cache_hits,
                )?;
                let next_dir = DirChild::Directory {
                    mode: raw.mode,
                    digest: child_digest,
                };
                if !matches!(
                    prev_child,
                    Some(DirChild::Directory { digest, .. }) if *digest == child_digest
                ) {
                    any_entry_changed = true;
                }
                entries.insert(name.to_owned(), next_dir);
            } else if file_type.is_file() {
                self.total_files += 1;
                let next_file = match prev_child {
                    Some(DirChild::File(prev)) if file_stat_matches(prev, raw) => {
                        *stat_cache_hits += 1;
                        prev.clone()
                    }
                    _ => {
                        any_entry_changed = true;
                        let blake3 = hash_file_contents(&child_abs, read_buf)?;
                        *files_rehashed += 1;
                        CachedFileStat {
                            len: raw.len,
                            mtime_sec: raw.mtime_sec,
                            mtime_nsec: raw.mtime_nsec,
                            mode: raw.mode,
                            ino: raw.ino,
                            blake3,
                        }
                    }
                };
                entries.insert(name.to_owned(), DirChild::File(next_file));
            }
        }

        if let Some(prev_node) = old_node
            && prev_node.entries.len() != entries.len()
        {
            any_entry_changed = true;
        }

        let digest = if !any_entry_changed
            && let Some(prev_node) = old_node
        {
            prev_node.digest
        } else {
            *dirs_recomputed += 1;
            compute_dir_digest(&entries)
        };

        self.dirs
            .insert(rel_dir.to_path_buf(), DirNode { entries, digest });
        Ok(digest)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_single_invalidation(
        &mut self,
        rel: &Path,
        read_buf: &mut [u8],
        dirty_by_depth: &mut BTreeMap<usize, BTreeSet<PathBuf>>,
        processed_in_batch: &mut HashSet<PathBuf>,
        files_rehashed: &mut usize,
        dirs_recomputed: &mut usize,
        stat_cache_hits: &mut usize,
    ) -> Result<(), RunError> {
        let abs = self.abs_path(rel);
        let meta_opt = match fs::symlink_metadata(&abs) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(RunError::Internal(format!(
                    "failed to stat {}: {err}",
                    abs.display()
                )));
            }
        };

        // Root directory invalidation.
        if rel.as_os_str().is_empty() {
            let Some(meta) = meta_opt else {
                return Err(RunError::Internal(format!(
                    "merkle root no longer exists: {}",
                    self.root.display()
                )));
            };
            if !meta.is_dir() {
                return Err(RunError::Internal(format!(
                    "merkle root is no longer a directory: {}",
                    self.root.display()
                )));
            }
            return self.reconcile_existing_dir(
                Path::new(""),
                read_buf,
                dirty_by_depth,
                processed_in_batch,
                files_rehashed,
                dirs_recomputed,
                stat_cache_hits,
            );
        }

        let Some((parent_rel, name_str)) = split_parent_and_name(rel) else {
            return Ok(());
        };
        let parent_rel = parent_rel.to_path_buf();
        let name = name_str.to_owned();

        // Deletion case.
        let Some(meta) = meta_opt else {
            self.remove_entry_from_parent(&parent_rel, &name, rel, dirty_by_depth);
            processed_in_batch.insert(rel.to_path_buf());
            return Ok(());
        };

        // If an ancestor directory does not exist in cache yet, scan from the highest missing
        // ancestor so newly created nested directory trees match cold build completely.
        if !self.dirs.contains_key(&parent_rel) {
            let highest_missing = self.highest_missing_dir_ancestor(&parent_rel);
            let highest_abs = self.abs_path(&highest_missing);
            let highest_meta = fs::symlink_metadata(&highest_abs).map_err(|err| {
                RunError::Internal(format!(
                    "failed to stat new ancestor directory {}: {err}",
                    highest_abs.display()
                ))
            })?;
            if highest_meta.is_dir() {
                let raw_dir = extract_raw_stat(&highest_meta);
                let sub_digest = self.scan_subtree_cold_recording(
                    &highest_missing,
                    read_buf,
                    processed_in_batch,
                    files_rehashed,
                    dirs_recomputed,
                )?;
                if let Some((anc_parent, anc_name)) = split_parent_and_name(&highest_missing) {
                    let anc_parent_buf = anc_parent.to_path_buf();
                    let anc_name_owned = anc_name.to_owned();
                    self.replace_parent_entry(
                        &anc_parent_buf,
                        &anc_name_owned,
                        &highest_missing,
                        DirChild::Directory {
                            mode: raw_dir.mode,
                            digest: sub_digest,
                        },
                        dirty_by_depth,
                    );
                }
            }
            return Ok(());
        }

        let file_type = meta.file_type();
        let raw = extract_raw_stat(&meta);

        if file_type.is_file() {
            let blake3 = hash_file_contents(&abs, read_buf)?;
            *files_rehashed += 1;
            let new_child = DirChild::File(CachedFileStat {
                len: raw.len,
                mtime_sec: raw.mtime_sec,
                mtime_nsec: raw.mtime_nsec,
                mode: raw.mode,
                ino: raw.ino,
                blake3,
            });
            self.replace_parent_entry(&parent_rel, &name, rel, new_child, dirty_by_depth);
            processed_in_batch.insert(rel.to_path_buf());
        } else if file_type.is_symlink() {
            let target_blake3 = hash_symlink_target(&abs)?;
            let new_child = DirChild::Symlink(CachedSymlinkStat {
                mtime_sec: raw.mtime_sec,
                mtime_nsec: raw.mtime_nsec,
                mode: raw.mode,
                ino: raw.ino,
                target_blake3,
            });
            self.replace_parent_entry(&parent_rel, &name, rel, new_child, dirty_by_depth);
            processed_in_batch.insert(rel.to_path_buf());
        } else if file_type.is_dir() {
            if self.dirs.contains_key(rel) {
                self.reconcile_existing_dir(
                    rel,
                    read_buf,
                    dirty_by_depth,
                    processed_in_batch,
                    files_rehashed,
                    dirs_recomputed,
                    stat_cache_hits,
                )?;
            } else {
                // Path was previously absent, a file, or a symlink, and is now a directory.
                let sub_digest = self.scan_subtree_cold_recording(
                    rel,
                    read_buf,
                    processed_in_batch,
                    files_rehashed,
                    dirs_recomputed,
                )?;
                self.replace_parent_entry(
                    &parent_rel,
                    &name,
                    rel,
                    DirChild::Directory {
                        mode: raw.mode,
                        digest: sub_digest,
                    },
                    dirty_by_depth,
                );
            }
            processed_in_batch.insert(rel.to_path_buf());
        } else {
            // Non-regular special file (FIFO, socket, device): not tracked.
            self.remove_entry_from_parent(&parent_rel, &name, rel, dirty_by_depth);
            processed_in_batch.insert(rel.to_path_buf());
        }

        Ok(())
    }

    /// Reconcile a single existing cached directory's direct children against disk without
    /// descending into unchanged existing subdirectories or re-reading stat-unchanged files.
    #[allow(clippy::too_many_arguments)]
    fn reconcile_existing_dir(
        &mut self,
        rel_dir: &Path,
        read_buf: &mut [u8],
        dirty_by_depth: &mut BTreeMap<usize, BTreeSet<PathBuf>>,
        processed_in_batch: &mut HashSet<PathBuf>,
        files_rehashed: &mut usize,
        dirs_recomputed: &mut usize,
        stat_cache_hits: &mut usize,
    ) -> Result<(), RunError> {
        let abs_dir = self.abs_path(rel_dir);
        let read_dir = fs::read_dir(&abs_dir).map_err(|err| {
            RunError::Internal(format!(
                "failed to read directory {}: {err}",
                abs_dir.display()
            ))
        })?;

        let mut disk_names: HashSet<String> = HashSet::new();
        for entry_res in read_dir {
            let entry = entry_res.map_err(|err| {
                RunError::Internal(format!(
                    "failed to iterate directory {}: {err}",
                    abs_dir.display()
                ))
            })?;
            let os_name = entry.file_name();
            let name = os_name.to_str().ok_or_else(|| {
                RunError::Internal(format!(
                    "non-UTF-8 directory entry under {}",
                    abs_dir.display()
                ))
            })?;
            if self.is_ignored_name(name) {
                continue;
            }
            disk_names.insert(name.to_owned());
        }

        let existing_names: Vec<String> = self
            .dirs
            .get(rel_dir)
            .map(|node| node.entries.keys().cloned().collect())
            .unwrap_or_default();

        let mut dir_modified = false;
        for old_name in existing_names {
            if !disk_names.contains(&old_name) {
                let child_rel = join_rel(rel_dir, &old_name);
                self.remove_entry_from_parent(rel_dir, &old_name, &child_rel, dirty_by_depth);
                dir_modified = true;
            }
        }

        let mut sorted_disk_names: Vec<String> = disk_names.into_iter().collect();
        sorted_disk_names.sort();

        for name in sorted_disk_names {
            let child_rel = join_rel(rel_dir, &name);
            let child_abs = abs_dir.join(&name);
            let meta = match fs::symlink_metadata(&child_abs) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(RunError::Internal(format!(
                        "failed to stat {}: {err}",
                        child_abs.display()
                    )));
                }
            };
            let file_type = meta.file_type();
            let raw = extract_raw_stat(&meta);
            let existing_child = self
                .dirs
                .get(rel_dir)
                .and_then(|node| node.entries.get(&name))
                .cloned();

            if file_type.is_file() {
                match existing_child {
                    Some(DirChild::File(prev)) if file_stat_matches(&prev, raw) => {
                        *stat_cache_hits += 1;
                    }
                    _ => {
                        let blake3 = hash_file_contents(&child_abs, read_buf)?;
                        *files_rehashed += 1;
                        self.replace_parent_entry(
                            rel_dir,
                            &name,
                            &child_rel,
                            DirChild::File(CachedFileStat {
                                len: raw.len,
                                mtime_sec: raw.mtime_sec,
                                mtime_nsec: raw.mtime_nsec,
                                mode: raw.mode,
                                ino: raw.ino,
                                blake3,
                            }),
                            dirty_by_depth,
                        );
                        processed_in_batch.insert(child_rel);
                        dir_modified = true;
                    }
                }
            } else if file_type.is_symlink() {
                match existing_child {
                    Some(DirChild::Symlink(prev))
                        if prev.ino == raw.ino
                            && prev.mtime_sec == raw.mtime_sec
                            && prev.mtime_nsec == raw.mtime_nsec
                            && prev.mode == raw.mode =>
                    {
                        *stat_cache_hits += 1;
                    }
                    _ => {
                        let target_blake3 = hash_symlink_target(&child_abs)?;
                        self.replace_parent_entry(
                            rel_dir,
                            &name,
                            &child_rel,
                            DirChild::Symlink(CachedSymlinkStat {
                                mtime_sec: raw.mtime_sec,
                                mtime_nsec: raw.mtime_nsec,
                                mode: raw.mode,
                                ino: raw.ino,
                                target_blake3,
                            }),
                            dirty_by_depth,
                        );
                        processed_in_batch.insert(child_rel);
                        dir_modified = true;
                    }
                }
            } else if file_type.is_dir() {
                if !matches!(existing_child, Some(DirChild::Directory { .. }))
                    || !self.dirs.contains_key(&child_rel)
                {
                    let sub_digest = self.scan_subtree_cold_recording(
                        &child_rel,
                        read_buf,
                        processed_in_batch,
                        files_rehashed,
                        dirs_recomputed,
                    )?;
                    self.replace_parent_entry(
                        rel_dir,
                        &name,
                        &child_rel,
                        DirChild::Directory {
                            mode: raw.mode,
                            digest: sub_digest,
                        },
                        dirty_by_depth,
                    );
                    dir_modified = true;
                }
            } else if existing_child.is_some() {
                self.remove_entry_from_parent(rel_dir, &name, &child_rel, dirty_by_depth);
                dir_modified = true;
            }
        }

        if dir_modified {
            mark_dirty(dirty_by_depth, rel_dir.to_path_buf());
        }
        Ok(())
    }

    fn scan_subtree_cold_recording(
        &mut self,
        rel_dir: &Path,
        read_buf: &mut [u8],
        processed_in_batch: &mut HashSet<PathBuf>,
        files_rehashed: &mut usize,
        dirs_recomputed: &mut usize,
    ) -> Result<[u8; 32], RunError> {
        let abs_dir = self.abs_path(rel_dir);
        let read_dir = fs::read_dir(&abs_dir).map_err(|err| {
            RunError::Internal(format!(
                "failed to read directory {}: {err}",
                abs_dir.display()
            ))
        })?;

        let mut entries: BTreeMap<String, DirChild> = BTreeMap::new();
        for entry_res in read_dir {
            let entry = entry_res.map_err(|err| {
                RunError::Internal(format!(
                    "failed to iterate directory {}: {err}",
                    abs_dir.display()
                ))
            })?;
            let os_name = entry.file_name();
            let name = os_name.to_str().ok_or_else(|| {
                RunError::Internal(format!(
                    "non-UTF-8 directory entry under {}",
                    abs_dir.display()
                ))
            })?;
            if self.is_ignored_name(name) {
                continue;
            }

            let child_rel = join_rel(rel_dir, name);
            let child_abs = abs_dir.join(name);
            let meta = fs::symlink_metadata(&child_abs).map_err(|err| {
                RunError::Internal(format!(
                    "failed to stat {}: {err}",
                    child_abs.display()
                ))
            })?;
            let file_type = meta.file_type();
            let raw = extract_raw_stat(&meta);

            if file_type.is_symlink() {
                let target_blake3 = hash_symlink_target(&child_abs)?;
                entries.insert(
                    name.to_owned(),
                    DirChild::Symlink(CachedSymlinkStat {
                        mtime_sec: raw.mtime_sec,
                        mtime_nsec: raw.mtime_nsec,
                        mode: raw.mode,
                        ino: raw.ino,
                        target_blake3,
                    }),
                );
                processed_in_batch.insert(child_rel);
            } else if file_type.is_dir() {
                let child_digest = self.scan_subtree_cold_recording(
                    &child_rel,
                    read_buf,
                    processed_in_batch,
                    files_rehashed,
                    dirs_recomputed,
                )?;
                entries.insert(
                    name.to_owned(),
                    DirChild::Directory {
                        mode: raw.mode,
                        digest: child_digest,
                    },
                );
            } else if file_type.is_file() {
                let blake3 = hash_file_contents(&child_abs, read_buf)?;
                *files_rehashed += 1;
                self.total_files += 1;
                entries.insert(
                    name.to_owned(),
                    DirChild::File(CachedFileStat {
                        len: raw.len,
                        mtime_sec: raw.mtime_sec,
                        mtime_nsec: raw.mtime_nsec,
                        mode: raw.mode,
                        ino: raw.ino,
                        blake3,
                    }),
                );
                processed_in_batch.insert(child_rel);
            }
        }

        let digest = compute_dir_digest(&entries);
        *dirs_recomputed += 1;
        self.dirs
            .insert(rel_dir.to_path_buf(), DirNode { entries, digest });
        processed_in_batch.insert(rel_dir.to_path_buf());
        Ok(digest)
    }

    fn highest_missing_dir_ancestor(&self, start_dir: &Path) -> PathBuf {
        let mut current = start_dir.to_path_buf();
        while let Some(parent) = current.parent() {
            if self.dirs.contains_key(parent) {
                return current;
            }
            if parent.as_os_str().is_empty() {
                return current;
            }
            current = parent.to_path_buf();
        }
        current
    }

    fn replace_parent_entry(
        &mut self,
        parent_rel: &Path,
        name: &str,
        child_rel: &Path,
        new_child: DirChild,
        dirty_by_depth: &mut BTreeMap<usize, BTreeSet<PathBuf>>,
    ) {
        let is_new_file = matches!(new_child, DirChild::File(_));
        let prev = self
            .dirs
            .get_mut(parent_rel)
            .and_then(|node| node.entries.insert(name.to_owned(), new_child));

        match prev {
            Some(DirChild::File(_)) => {
                if !is_new_file {
                    self.total_files = self.total_files.saturating_sub(1);
                }
            }
            Some(DirChild::Directory { .. }) => {
                // Only purge if the new entry is NOT a directory (if it is a directory, the
                // caller has already populated the new subtree at `child_rel`).
                if !matches!(
                    self.dirs
                        .get(parent_rel)
                        .and_then(|n| n.entries.get(name)),
                    Some(DirChild::Directory { .. })
                ) {
                    self.purge_dir_subtree(child_rel);
                }
                if is_new_file {
                    self.total_files += 1;
                }
            }
            Some(DirChild::Symlink(_)) | None => {
                if is_new_file {
                    self.total_files += 1;
                }
            }
        }

        mark_dirty(dirty_by_depth, parent_rel.to_path_buf());
    }

    fn remove_entry_from_parent(
        &mut self,
        parent_rel: &Path,
        name: &str,
        child_rel: &Path,
        dirty_by_depth: &mut BTreeMap<usize, BTreeSet<PathBuf>>,
    ) {
        let removed = self
            .dirs
            .get_mut(parent_rel)
            .and_then(|node| node.entries.remove(name));

        match removed {
            Some(DirChild::File(_)) => {
                self.total_files = self.total_files.saturating_sub(1);
                mark_dirty(dirty_by_depth, parent_rel.to_path_buf());
            }
            Some(DirChild::Directory { .. }) => {
                self.purge_dir_subtree(child_rel);
                mark_dirty(dirty_by_depth, parent_rel.to_path_buf());
            }
            Some(DirChild::Symlink(_)) => {
                mark_dirty(dirty_by_depth, parent_rel.to_path_buf());
            }
            None => {}
        }
    }

    fn purge_dir_subtree(&mut self, rel_dir: &Path) {
        let mut stack = vec![rel_dir.to_path_buf()];
        while let Some(dir_path) = stack.pop() {
            if let Some(node) = self.dirs.remove(&dir_path) {
                for (name, child) in node.entries {
                    match child {
                        DirChild::File(_) => {
                            self.total_files = self.total_files.saturating_sub(1);
                        }
                        DirChild::Directory { .. } => {
                            stack.push(join_rel(&dir_path, &name));
                        }
                        DirChild::Symlink(_) => {}
                    }
                }
            }
        }
    }

    fn recompute_dirty_ancestors(
        &mut self,
        dirty_by_depth: &mut BTreeMap<usize, BTreeSet<PathBuf>>,
        dirs_recomputed: &mut usize,
    ) {
        while let Some((_depth, dirs_at_depth)) = dirty_by_depth.pop_last() {
            for dir_path in dirs_at_depth {
                let Some(node) = self.dirs.get_mut(&dir_path) else {
                    continue;
                };
                let new_digest = compute_dir_digest(&node.entries);
                node.digest = new_digest;
                *dirs_recomputed += 1;

                if let Some((parent_path, child_name)) = split_parent_and_name(&dir_path) {
                    let parent_buf = parent_path.to_path_buf();
                    if let Some(parent_node) = self.dirs.get_mut(&parent_buf)
                        && let Some(DirChild::Directory { digest, .. }) =
                            parent_node.entries.get_mut(child_name)
                        && *digest != new_digest
                    {
                        *digest = new_digest;
                        mark_dirty(dirty_by_depth, parent_buf);
                    }
                }
            }
        }
    }
}

fn compute_dir_digest(entries: &BTreeMap<String, DirChild>) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key(MERKLE_DIR_DERIVE_CONTEXT);
    for (entry_name, child) in entries {
        let (kind_tag, canonical_mode, child_cv) = match child {
            DirChild::File(stat) => (KIND_TAG_FILE, canonical_file_mode(stat.mode), &stat.blake3),
            DirChild::Directory { digest, .. } => (KIND_TAG_DIR, CANONICAL_DIR_MODE, digest),
            DirChild::Symlink(stat) => (
                KIND_TAG_SYMLINK,
                CANONICAL_SYMLINK_MODE,
                &stat.target_blake3,
            ),
        };
        let name_len = u64::try_from(entry_name.len()).unwrap_or(u64::MAX);
        hasher.update(&name_len.to_le_bytes());
        hasher.update(entry_name.as_bytes());
        hasher.update(&[kind_tag]);
        hasher.update(&canonical_mode.to_le_bytes());
        hasher.update(child_cv);
    }
    *hasher.finalize().as_bytes()
}

fn canonical_file_mode(raw_mode: u32) -> u32 {
    if (raw_mode & 0o111) != 0 {
        CANONICAL_FILE_MODE_EXEC
    } else {
        CANONICAL_FILE_MODE_REGULAR
    }
}

fn file_stat_matches(prev: &CachedFileStat, raw: RawStat) -> bool {
    prev.ino == raw.ino
        && prev.len == raw.len
        && prev.mtime_sec == raw.mtime_sec
        && prev.mtime_nsec == raw.mtime_nsec
        && prev.mode == raw.mode
}

fn hash_file_fast_adaptive(path: &Path, len: u64) -> Result<[u8; 32], RunError> {
    if len >= crate::blake3_fast::MMAP_THRESHOLD_BYTES {
        return Ok(*crate::blake3_fast::fast_hash_file(path)?.as_bytes());
    }
    let mut stack_buf = [0u8; 4096];
    hash_file_contents(path, &mut stack_buf)
}

fn hash_file_contents(path: &Path, read_buf: &mut [u8]) -> Result<[u8; 32], RunError> {
    let mut file = fs::File::open(path).map_err(|err| {
        RunError::Internal(format!("failed to open file {}: {err}", path.display()))
    })?;
    let mut hasher = blake3::Hasher::new();
    loop {
        let n = file.read(read_buf).map_err(|err| {
            RunError::Internal(format!("failed to read file {}: {err}", path.display()))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&read_buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

fn hash_symlink_target(path: &Path) -> Result<[u8; 32], RunError> {
    let target = fs::read_link(path).map_err(|err| {
        RunError::Internal(format!("failed to read symlink {}: {err}", path.display()))
    })?;
    let mut hasher = blake3::Hasher::new_derive_key(MERKLE_SYMLINK_DERIVE_CONTEXT);
    hasher.update(target.as_os_str().as_encoded_bytes());
    Ok(*hasher.finalize().as_bytes())
}

#[cfg(unix)]
fn extract_raw_stat(meta: &fs::Metadata) -> RawStat {
    use std::os::unix::fs::MetadataExt;
    RawStat {
        len: meta.len(),
        mtime_sec: meta.mtime(),
        mtime_nsec: u32::try_from(meta.mtime_nsec()).unwrap_or(0),
        mode: meta.mode(),
        ino: meta.ino(),
    }
}

#[cfg(not(unix))]
fn extract_raw_stat(meta: &fs::Metadata) -> RawStat {
    let (mtime_sec, mtime_nsec) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or((0, 0), |d| {
            (
                i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                d.subsec_nanos(),
            )
        });
    let mode = if meta.is_dir() {
        CANONICAL_DIR_MODE
    } else {
        CANONICAL_FILE_MODE_REGULAR
    };
    RawStat {
        len: meta.len(),
        mtime_sec,
        mtime_nsec,
        mode,
        ino: 0,
    }
}

fn join_rel(dir: &Path, name: &str) -> PathBuf {
    if dir.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        dir.join(name)
    }
}

fn split_parent_and_name(rel: &Path) -> Option<(&Path, &str)> {
    let name = rel.file_name()?.to_str()?;
    let parent = rel.parent().unwrap_or_else(|| Path::new(""));
    Some((parent, name))
}

fn path_depth(rel: &Path) -> usize {
    if rel.as_os_str().is_empty() {
        0
    } else {
        rel.components().count()
    }
}

fn mark_dirty(dirty_by_depth: &mut BTreeMap<usize, BTreeSet<PathBuf>>, dir_path: PathBuf) {
    let depth = path_depth(&dir_path);
    dirty_by_depth.entry(depth).or_default().insert(dir_path);
}

fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = fs::canonicalize(path) {
        return Some(canon);
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canon_parent) = fs::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                canon_parent.push(part);
            }
            return Some(canon_parent);
        }
        cur = parent;
    }
    None
}

fn elapsed_micros(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Generate a realistic 50-crate / 1,000-file monorepo workspace:
    /// `crates/crate_00/src/mod_00.rs` .. `crates/crate_49/src/mod_19.rs`
    /// plus ignored `.git/` and `target/` directories to prove ignores stay excluded.
    fn generate_monorepo_1000_files() -> (TempDir, Vec<PathBuf>) {
        let dir = TempDir::new().expect("create tempdir");
        let root = dir.path();

        // Ignored directories that must never affect digests or counts.
        fs::create_dir_all(root.join(".git/objects")).expect("mkdir .git");
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write .git/HEAD");
        fs::create_dir_all(root.join("target/debug")).expect("mkdir target");
        fs::write(root.join("target/debug/noise.bin"), vec![0xABu8; 4096])
            .expect("write target noise");

        let mut file_paths = Vec::with_capacity(1000);
        for crate_idx in 0..50usize {
            let src_dir = root
                .join("crates")
                .join(format!("crate_{crate_idx:02}"))
                .join("src");
            fs::create_dir_all(&src_dir).expect("mkdir crate src");
            for file_idx in 0..20usize {
                let file_path = src_dir.join(format!("mod_{file_idx:02}.rs"));
                let body = format!(
                    "// crate {crate_idx:02}, module {file_idx:02}\npub fn val_{crate_idx}_{file_idx}() -> u64 {{ {} }}\n{}",
                    crate_idx * 100 + file_idx,
                    "const PADDING: &str = \"mantle-merkle-dir-cache-benchmark-payload\";\n"
                        .repeat(32)
                );
                fs::write(&file_path, body).expect("write source file");
                file_paths.push(file_path);
            }
        }
        assert_eq!(file_paths.len(), 1000);
        (dir, file_paths)
    }

    #[test]
    fn incremental_single_file_edit_on_1000_file_tree_matches_cold_and_is_20x_faster() {
        let (tmp, files) = generate_monorepo_1000_files();
        let root = tmp.path();

        let (mut cache, build_stats) = MerkleDirCache::build(root).expect("cold build");
        assert_eq!(build_stats.total_files, 1000);
        assert_eq!(build_stats.files_rehashed, 1000);
        assert_eq!(cache.total_files(), 1000);

        // Edit a single file deep inside crate_23/src/mod_11.rs.
        let edited = &files[23 * 20 + 11];
        fs::write(
            edited,
            "// edited file\npub fn val_23_11() -> u64 { 999_999 }\n",
        )
        .expect("edit one file");

        // Measure incremental update vs cold rebuild in nanoseconds for accurate speedup ratio.
        let inc_start = Instant::now();
        let inc_stats = cache
            .invalidate_paths(std::slice::from_ref(edited))
            .expect("incremental invalidate");
        let inc_ns = inc_start.elapsed().as_nanos().max(1);

        let cold_start = Instant::now();
        let (cold_cache, cold_stats) = MerkleDirCache::build(root).expect("cold rebuild");
        let cold_ns = cold_start.elapsed().as_nanos().max(1);

        assert_eq!(inc_stats.files_rehashed, 1, "must rehash exactly 1 file");
        assert!(
            inc_stats.dirs_recomputed <= 4,
            "expected <= 4 ancestor dirs recomputed, got {}",
            inc_stats.dirs_recomputed
        );
        assert_eq!(inc_stats.total_files, 1000);
        assert_eq!(
            inc_stats.root_digest, cold_stats.root_digest,
            "incremental root digest must be bit-for-bit identical to cold rebuild"
        );
        assert_eq!(cache.root_digest(), cold_cache.root_digest());
        assert_eq!(cache.root_digest_hex(), cold_cache.root_digest_hex());
        assert_eq!(cache.root_digest_hex().len(), 64);

        let speedup = cold_ns as f64 / inc_ns as f64;
        assert!(
            speedup >= 20.0,
            "expected >= 20x speedup over cold build, got {speedup:.1}x (cold={cold_ns}ns, inc={inc_ns}ns)"
        );
    }

    #[test]
    fn create_delete_chmod_and_subdir_rename_match_cold_rebuild_bit_for_bit() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();

        fs::create_dir_all(root.join("pkg_a/sub")).expect("mkdir pkg_a/sub");
        fs::create_dir_all(root.join("pkg_b")).expect("mkdir pkg_b");
        fs::write(root.join("pkg_a/lib.rs"), "pub fn a() {}\n").expect("write pkg_a/lib.rs");
        fs::write(root.join("pkg_a/sub/helper.sh"), "#!/bin/sh\necho hi\n")
            .expect("write helper.sh");
        fs::write(root.join("pkg_b/lib.rs"), "pub fn b() {}\n").expect("write pkg_b/lib.rs");

        let (mut cache, _) = MerkleDirCache::build(root).expect("initial build");
        let initial_digest = cache.root_digest();

        // 1. File creation (both in existing dir and in a brand-new nested dir).
        let created_existing = root.join("pkg_a/new_file.rs");
        fs::write(&created_existing, "pub const X: u32 = 7;\n").expect("create file");
        let stats = cache
            .invalidate_paths(std::slice::from_ref(&created_existing))
            .expect("invalidate created file");
        assert_eq!(stats.files_rehashed, 1);
        let (cold, _) = MerkleDirCache::build(root).expect("cold after create");
        assert_eq!(cache.root_digest(), cold.root_digest());
        assert_eq!(cache.total_files(), cold.total_files());
        assert_ne!(cache.root_digest(), initial_digest);

        let created_nested = root.join("pkg_c/deep/item.rs");
        fs::create_dir_all(created_nested.parent().expect("parent")).expect("mkdir pkg_c/deep");
        fs::write(&created_nested, "pub const NESTED: bool = true;\n").expect("write nested");
        cache
            .invalidate_paths(std::slice::from_ref(&created_nested))
            .expect("invalidate nested create");
        let (cold, _) = MerkleDirCache::build(root).expect("cold after nested create");
        assert_eq!(cache.root_digest(), cold.root_digest());
        assert_eq!(cache.total_files(), cold.total_files());

        // 2. Executable permission flip (`chmod +x` and back `chmod -x`).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = root.join("pkg_a/sub/helper.sh");
            let before_chmod = cache.root_digest();
            let mut perms = fs::metadata(&script).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script, perms).expect("chmod +x");

            let stats = cache
                .invalidate_paths(std::slice::from_ref(&script))
                .expect("invalidate chmod +x");
            assert_eq!(stats.files_rehashed, 1);
            let (cold, _) = MerkleDirCache::build(root).expect("cold after chmod +x");
            assert_eq!(cache.root_digest(), cold.root_digest());
            assert_ne!(
                cache.root_digest(),
                before_chmod,
                "chmod +x must change root_digest"
            );

            // Flip executable bit back off -> must restore exact previous digest.
            let mut perms = fs::metadata(&script).expect("meta").permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&script, perms).expect("chmod -x");
            cache
                .invalidate_paths(std::slice::from_ref(&script))
                .expect("invalidate chmod -x");
            assert_eq!(cache.root_digest(), before_chmod);
        }

        // 3. File deletion.
        fs::remove_file(&created_existing).expect("remove file");
        let stats = cache
            .invalidate_paths(std::slice::from_ref(&created_existing))
            .expect("invalidate deleted file");
        assert_eq!(stats.files_rehashed, 0);
        let (cold, _) = MerkleDirCache::build(root).expect("cold after delete");
        assert_eq!(cache.root_digest(), cold.root_digest());
        assert_eq!(cache.total_files(), cold.total_files());

        // 4. Subdirectory rename (both explicit [old, new] and parent-dir invalidation).
        let old_sub = root.join("pkg_a/sub");
        let new_sub = root.join("pkg_a/sub_renamed");
        fs::rename(&old_sub, &new_sub).expect("rename subdir");
        cache
            .invalidate_paths(&[old_sub.clone(), new_sub.clone()])
            .expect("invalidate renamed subdir");
        let (cold, _) = MerkleDirCache::build(root).expect("cold after subdir rename");
        assert_eq!(cache.root_digest(), cold.root_digest());
        assert_eq!(cache.total_files(), cold.total_files());
        assert!(cache.dir_digest(Path::new("pkg_a/sub")).is_none());
        assert_eq!(
            cache.dir_digest(Path::new("pkg_a/sub_renamed")),
            cold.dir_digest(Path::new("pkg_a/sub_renamed"))
        );

        // Rename back and invalidate via parent directory path (`pkg_a`).
        fs::rename(&new_sub, &old_sub).expect("rename subdir back");
        cache
            .invalidate_paths(&[PathBuf::from("pkg_a")])
            .expect("invalidate parent dir after rename");
        let (cold, _) = MerkleDirCache::build(root).expect("cold after parent-dir rename");
        assert_eq!(cache.root_digest(), cold.root_digest());
        assert_eq!(cache.total_files(), cold.total_files());
    }

    #[test]
    fn dir_digest_stays_unchanged_for_unaffected_sibling_crates() {
        let (tmp, files) = generate_monorepo_1000_files();
        let root = tmp.path();
        let (mut cache, _) = MerkleDirCache::build(root).expect("build");

        let crate_00_before = cache
            .dir_digest(Path::new("crates/crate_00"))
            .expect("crate_00 digest");
        let crate_01_before = cache
            .dir_digest(Path::new("crates/crate_01"))
            .expect("crate_01 digest");
        let crate_49_before = cache
            .dir_digest(Path::new("crates/crate_49"))
            .expect("crate_49 digest");
        let root_before = cache.root_digest();

        // Edit a file inside crate_01 only.
        let crate_01_file = &files[20 + 5];
        fs::write(crate_01_file, "// modified crate_01\n").expect("modify crate_01");
        cache
            .invalidate_paths(std::slice::from_ref(crate_01_file))
            .expect("invalidate crate_01 file");

        assert_eq!(
            cache.dir_digest(Path::new("crates/crate_00")),
            Some(crate_00_before),
            "sibling crate_00 digest must remain unchanged"
        );
        assert_eq!(
            cache.dir_digest(Path::new("crates/crate_49")),
            Some(crate_49_before),
            "sibling crate_49 digest must remain unchanged"
        );
        assert_ne!(
            cache.dir_digest(Path::new("crates/crate_01")),
            Some(crate_01_before),
            "edited crate_01 digest must change"
        );
        assert_ne!(cache.root_digest(), root_before);

        // Lookup also works with `./` prefix and absolute paths.
        assert_eq!(
            cache.dir_digest(Path::new("./crates/crate_00/")),
            Some(crate_00_before)
        );
        assert_eq!(
            cache.dir_digest(&root.join("crates/crate_00")),
            Some(crate_00_before)
        );
        assert_eq!(cache.dir_digest(Path::new(".")), Some(cache.root_digest()));
        assert_eq!(cache.dir_digest(Path::new("")), Some(cache.root_digest()));
    }

    #[test]
    fn symlinks_type_transitions_ignores_stat_scan_and_serde_roundtrip() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();

        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::write(root.join("src/a.rs"), "fn a() {}\n").expect("write a.rs");
        fs::write(root.join("src/b.rs"), "fn b() {}\n").expect("write b.rs");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("a.rs", root.join("src/link_a")).expect("symlink");
            std::os::unix::fs::symlink("/nonexistent/dangling", root.join("src/dangling"))
                .expect("dangling symlink");
        }

        let (mut cache, _) = MerkleDirCache::build(root).expect("build");

        // Fallback stat scan with no changes hits cache for every file and hashes 0 files.
        let scan_clean = cache.refresh_stat_scan().expect("clean stat scan");
        assert_eq!(scan_clean.files_rehashed, 0);
        assert_eq!(scan_clean.dirs_recomputed, 0);
        assert!(scan_clean.stat_cache_hits >= 2);

        // Editing an ignored path under `.git` or `target` must be a complete no-op.
        fs::create_dir_all(root.join(".git")).expect("mkdir .git");
        fs::write(root.join(".git/index"), "dirty").expect("write .git/index");
        let ignored_stats = cache
            .invalidate_paths(&[root.join(".git/index"), PathBuf::from("target/foo.o")])
            .expect("invalidate ignored");
        assert_eq!(ignored_stats.files_rehashed, 0);
        assert_eq!(ignored_stats.dirs_recomputed, 0);

        // Type transitions at the same path: file -> symlink -> directory -> deleted.
        let morph = root.join("src/morph");
        fs::write(&morph, "initial file").expect("create morph file");
        cache
            .invalidate_paths(std::slice::from_ref(&morph))
            .expect("morph file");
        assert_eq!(
            cache.root_digest(),
            MerkleDirCache::build(root).expect("cold").0.root_digest()
        );

        #[cfg(unix)]
        {
            fs::remove_file(&morph).expect("rm morph file");
            std::os::unix::fs::symlink("b.rs", &morph).expect("morph symlink");
            cache
                .invalidate_paths(std::slice::from_ref(&morph))
                .expect("morph symlink");
            let (cold, _) = MerkleDirCache::build(root).expect("cold symlink");
            assert_eq!(cache.root_digest(), cold.root_digest());
            assert_eq!(cache.total_files(), cold.total_files());

            fs::remove_file(&morph).expect("rm morph symlink");
        }
        #[cfg(not(unix))]
        {
            fs::remove_file(&morph).expect("rm morph file");
        }

        fs::create_dir_all(morph.join("inner")).expect("morph dir");
        fs::write(morph.join("inner/leaf.txt"), "leaf").expect("write leaf");
        cache
            .invalidate_paths(std::slice::from_ref(&morph))
            .expect("morph dir");
        let (cold, _) = MerkleDirCache::build(root).expect("cold morph dir");
        assert_eq!(cache.root_digest(), cold.root_digest());
        assert_eq!(cache.total_files(), cold.total_files());

        fs::remove_dir_all(&morph).expect("rm morph dir");
        cache
            .invalidate_paths(std::slice::from_ref(&morph))
            .expect("delete morph dir");
        let (cold, _) = MerkleDirCache::build(root).expect("cold delete morph dir");
        assert_eq!(cache.root_digest(), cold.root_digest());
        assert_eq!(cache.total_files(), cold.total_files());

        // Serde JSON round-trip preserves full cache state and continues updating accurately.
        let json = serde_json::to_string(&cache).expect("serialize cache");
        let mut restored: MerkleDirCache =
            serde_json::from_str(&json).expect("deserialize cache");
        assert_eq!(restored, cache);

        // Mutate a file on disk without notify, then verify refresh_stat_scan catches it.
        fs::write(root.join("src/a.rs"), "fn a() { let _ = 42; }\n").expect("modify a.rs");
        let scan_after = restored.refresh_stat_scan().expect("stat scan after edit");
        assert_eq!(scan_after.files_rehashed, 1);
        assert!(scan_after.stat_cache_hits >= 1);
        let (cold, _) = MerkleDirCache::build(root).expect("cold after stat scan");
        assert_eq!(restored.root_digest(), cold.root_digest());
        assert_eq!(restored.total_files(), cold.total_files());
    }
}
