//! Canonical in-memory repository tree snapshots and domain-separated BLAKE3 digests.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::DrvcsError;

/// Maximum number of files permitted in a single [`TreeSnapshot`].
pub const MAX_TREE_FILES: usize = 4096;

/// Maximum size in bytes of a single file in a [`TreeSnapshot`].
pub const MAX_FILE_BYTES: usize = 1_048_576;

/// Maximum length in bytes of a repository-relative path.
pub const MAX_PATH_BYTES: usize = 1024;

/// Domain separation prefix for canonical tree hashing.
pub const TREE_DIGEST_DOMAIN: &[u8] = b"mantle-drvcs-tree-v1\0";

/// Required prefix on all formatted BLAKE3 digests.
pub const BLAKE3_PREFIX: &str = "blake3:";

/// Required lowercase hex character length after [`BLAKE3_PREFIX`].
pub const BLAKE3_HEX_LEN: usize = 64;

fn hex_nibble(nibble: u8) -> char {
    match nibble & 0x0f {
        0 => '0',
        1 => '1',
        2 => '2',
        3 => '3',
        4 => '4',
        5 => '5',
        6 => '6',
        7 => '7',
        8 => '8',
        9 => '9',
        10 => 'a',
        11 => 'b',
        12 => 'c',
        13 => 'd',
        14 => 'e',
        _ => 'f',
    }
}

/// Format a [`blake3::Hash`] as `"blake3:<64 lowercase hex>"`.
pub fn format_blake3_digest(hash: blake3::Hash) -> String {
    let mut output = String::with_capacity(BLAKE3_PREFIX.len() + BLAKE3_HEX_LEN);
    output.push_str(BLAKE3_PREFIX);
    for &byte in hash.as_bytes() {
        output.push(hex_nibble(byte >> 4));
        output.push(hex_nibble(byte));
    }
    debug_assert_eq!(output.len(), BLAKE3_PREFIX.len() + BLAKE3_HEX_LEN);
    output
}

/// Compute `"blake3:<64 lowercase hex>"` over raw bytes.
pub fn blake3_bytes(bytes: &[u8]) -> String {
    format_blake3_digest(blake3::hash(bytes))
}

/// Compute a domain-separated `"blake3:<64 lowercase hex>"` over a canonical JSON payload.
pub fn domain_json_digest<T: Serialize>(domain: &[u8], value: &T) -> Result<String, DrvcsError> {
    let payload = serde_json::to_vec(value).map_err(|err| DrvcsError::SerializationError {
        reason: err.to_string(),
    })?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(&payload);
    Ok(format_blake3_digest(hasher.finalize()))
}

/// Validate that `digest` matches `"blake3:<64 lowercase hex>"`.
pub fn validate_blake3_digest(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix(BLAKE3_PREFIX) else {
        return false;
    };
    hex.len() == BLAKE3_HEX_LEN && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validate a canonical repository-relative file path.
///
/// Rejects empty paths, paths exceeding [`MAX_PATH_BYTES`], leading or trailing `/`,
/// duplicate `//`, `.` or `..` segments, `\\`, and NUL bytes.
pub fn validate_repo_path(path: &str) -> Result<(), DrvcsError> {
    if path.is_empty() {
        return Err(invalid_path(path, "path must not be empty"));
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(invalid_path(path, "path exceeds MAX_PATH_BYTES"));
    }
    if path.as_bytes().contains(&0) {
        return Err(invalid_path(path, "path must not contain NUL bytes"));
    }
    if path.contains('\\') {
        return Err(invalid_path(path, "path must not contain backslashes"));
    }
    if path.starts_with('/') {
        return Err(invalid_path(path, "path must be repo-relative without leading `/`"));
    }
    if path.ends_with('/') {
        return Err(invalid_path(path, "path must not have a trailing `/`"));
    }
    for segment in path.split('/') {
        if segment.is_empty() {
            return Err(invalid_path(path, "path must not contain duplicate `/`"));
        }
        if segment == "." || segment == ".." {
            return Err(invalid_path(path, "path must not contain `.` or `..` segments"));
        }
    }
    Ok(())
}

/// Validate a path prefix used to scope repository-wide transforms.
///
/// An empty prefix matches all files; any non-empty prefix must satisfy [`validate_repo_path`].
pub fn validate_path_prefix(prefix: &str) -> Result<(), DrvcsError> {
    if prefix.is_empty() {
        return Ok(());
    }
    validate_repo_path(prefix)
}

/// Return `true` when `path` equals `prefix` or is nested strictly beneath `prefix/`.
/// An empty `prefix` matches every path.
pub fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    path == prefix || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
}

fn invalid_path(path: &str, reason: &str) -> DrvcsError {
    DrvcsError::InvalidPath {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}

/// Canonical, bounded in-memory repository tree mapping repo-relative paths to file bytes.
#[derive(Clone, Debug, Eq, PartialEq, Default, Serialize, Deserialize)]
pub struct TreeSnapshot {
    files: BTreeMap<String, Vec<u8>>,
}

impl TreeSnapshot {
    /// Create an empty tree snapshot.
    pub fn new() -> Self {
        Self { files: BTreeMap::new() }
    }

    /// Construct a validated [`TreeSnapshot`] from an existing map of paths to bytes.
    pub fn from_files(files: BTreeMap<String, Vec<u8>>) -> Result<Self, DrvcsError> {
        let snapshot = Self { files };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Validate all structural bounds and repo-relative path invariants.
    pub fn validate(&self) -> Result<(), DrvcsError> {
        if self.files.len() > MAX_TREE_FILES {
            return Err(DrvcsError::TreeTooManyFiles {
                count: self.files.len(),
                max: MAX_TREE_FILES,
            });
        }
        for (path, content) in &self.files {
            validate_repo_path(path)?;
            if content.len() > MAX_FILE_BYTES {
                return Err(DrvcsError::FileTooLarge {
                    path: path.clone(),
                    size: content.len(),
                    max: MAX_FILE_BYTES,
                });
            }
        }
        Ok(())
    }

    /// Insert or replace a validated file entry while enforcing tree and file size bounds.
    pub fn insert(&mut self, path: String, content: Vec<u8>) -> Result<(), DrvcsError> {
        validate_repo_path(&path)?;
        if content.len() > MAX_FILE_BYTES {
            return Err(DrvcsError::FileTooLarge {
                path,
                size: content.len(),
                max: MAX_FILE_BYTES,
            });
        }
        if !self.files.contains_key(&path) && self.files.len() >= MAX_TREE_FILES {
            return Err(DrvcsError::TreeTooManyFiles {
                count: self.files.len().saturating_add(1),
                max: MAX_TREE_FILES,
            });
        }
        self.files.insert(path, content);
        debug_assert!(self.files.len() <= MAX_TREE_FILES);
        Ok(())
    }

    /// Remove a file path if present.
    pub fn remove(&mut self, path: &str) -> Option<Vec<u8>> {
        self.files.remove(path)
    }

    /// Borrow file bytes at `path` if present.
    pub fn get(&self, path: &str) -> Option<&[u8]> {
        self.files.get(path).map(Vec::as_slice)
    }

    /// Return `true` if `path` exists in the snapshot.
    pub fn contains_path(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    /// Number of files stored in the snapshot.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Return `true` if the snapshot contains no files.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Read-only view of the canonical sorted file map.
    pub fn files(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.files
    }

    /// Deterministic domain-separated BLAKE3 digest of the entire tree.
    ///
    /// Hashes `"mantle-drvcs-tree-v1\0"` followed by each sorted entry's
    /// `(path_len_u64_le, path_bytes, content_len_u64_le, blake3(content))`.
    pub fn tree_blake3(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(TREE_DIGEST_DOMAIN);
        for (path, content) in &self.files {
            let path_len = u64::try_from(path.len()).unwrap_or(u64::MAX);
            let content_len = u64::try_from(content.len()).unwrap_or(u64::MAX);
            let content_hash = blake3::hash(content);
            hasher.update(&path_len.to_le_bytes());
            hasher.update(path.as_bytes());
            hasher.update(&content_len.to_le_bytes());
            hasher.update(content_hash.as_bytes());
        }
        format_blake3_digest(hasher.finalize())
    }

    /// Return the canonically sorted list of paths that differ between `self` and `other`.
    pub fn diff_paths(&self, other: &Self) -> Vec<String> {
        let mut changed = Vec::new();
        for (path, left_bytes) in &self.files {
            match other.files.get(path) {
                Some(right_bytes) if right_bytes == left_bytes => {}
                _ => changed.push(path.clone()),
            }
        }
        for path in other.files.keys() {
            if !self.files.contains_key(path) {
                changed.push(path.clone());
            }
        }
        changed.sort();
        changed
    }
}
