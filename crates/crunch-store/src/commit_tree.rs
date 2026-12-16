//! Canonical BLAKE3 source-tree normalization and `drv_id -> tree_id` index.
//!
//! Normalizes source-tree entries (sorted relative paths, canonical POSIX
//! permissions, normalized symlink targets, wall-clock timestamps excluded)
//! into a deterministic domain-separated BLAKE3 `tree_id`, and maintains an
//! in-memory and store-backed `CommitDerivationTreeIndex` with reverse lookup
//! and fail-closed equivocation detection.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

/// Domain separation label for canonical source-tree BLAKE3 hashing.
pub const CANONICAL_TREE_HASH_DOMAIN: &str = "mantle.vcs.canonical-tree.v1";
/// Schema identifier for the persisted commit-derivation tree index.
pub const COMMIT_TREE_INDEX_SCHEMA: &str = "mantle.vcs.commit-derivation-tree-index.v1";
/// Required byte length of a canonical lowercase hexadecimal BLAKE3 digest.
pub const BLAKE3_HEX_LEN_BYTES: u32 = 64;
/// Maximum number of entries admitted in a single canonical source tree.
pub const MAX_CANONICAL_TREE_ENTRIES: u32 = 1_048_576;
/// Maximum normalized relative path length in bytes.
pub const MAX_CANONICAL_PATH_BYTES: u32 = 4_096;
/// Maximum normalized symlink target length in bytes.
pub const MAX_CANONICAL_SYMLINK_TARGET_BYTES: u32 = 4_096;
/// Maximum `drv_id -> tree_id` mappings stored in one index instance.
pub const MAX_COMMIT_TREE_INDEX_MAPPINGS: u32 = 1_048_576;
/// Maximum directory depth when walking an on-disk source tree.
pub const MAX_DISK_WALK_DEPTH: u32 = 256;
/// Canonical POSIX mode for regular non-executable files.
pub const CANONICAL_FILE_MODE_REGULAR: u32 = 0o644;
/// Canonical POSIX mode for regular executable files.
pub const CANONICAL_FILE_MODE_EXECUTABLE: u32 = 0o755;
/// Canonical POSIX mode for symbolic links.
pub const CANONICAL_SYMLINK_MODE: u32 = 0o120_000;
/// Canonical POSIX mode for explicit empty directories.
pub const CANONICAL_DIR_MODE: u32 = 0o755;

const COMMIT_TREE_INDEX_FILE_NAME: &str = "commit_derivation_tree_index.json";
const COMMIT_TREE_INDEX_TMP_FILE_NAME: &str = "commit_derivation_tree_index.json.tmp";
const POSIX_EXEC_MASK: u32 = 0o111;

const _: () = assert!(BLAKE3_HEX_LEN_BYTES == 64);
const _: () = assert!(MAX_CANONICAL_TREE_ENTRIES > 0);
const _: () = assert!(MAX_COMMIT_TREE_INDEX_MAPPINGS > 0);

/// Fail-closed errors for canonical source-tree hashing and index operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CanonicalTreeError {
    #[error("canonical tree entry path must not be empty")]
    EmptyPath,

    #[error("canonical tree entry path '{path}' length {len_bytes} exceeds limit {max_bytes}")]
    PathTooLong {
        path: String,
        len_bytes: u64,
        max_bytes: u32,
    },

    #[error("canonical tree entry path must be relative, not absolute: '{path}'")]
    AbsolutePath { path: String },

    #[error("canonical tree entry path contains forbidden traversal segment '..': '{path}'")]
    PathTraversal { path: String },

    #[error("canonical tree entry path '{path}' is invalid: {reason}")]
    InvalidPath { path: String, reason: String },

    #[error("canonical tree contains duplicate normalized path: '{path}'")]
    DuplicatePath { path: String },

    #[error("canonical tree path '{path}' conflicts with non-directory prefix '{existing}'")]
    PathConflict { path: String, existing: String },

    #[error("canonical symlink at '{path}' must have a non-empty target")]
    EmptySymlinkTarget { path: String },

    #[error("canonical symlink at '{path}' target length {len_bytes} exceeds limit {max_bytes}")]
    SymlinkTargetTooLong {
        path: String,
        len_bytes: u64,
        max_bytes: u32,
    },

    #[error("canonical symlink at '{path}' has invalid target: {reason}")]
    InvalidSymlinkTarget { path: String, reason: String },

    #[error("canonical tree entry count {entry_count} exceeds limit {max_entries}")]
    TooManyEntries { entry_count: u64, max_entries: u32 },

    #[error("directory walk depth at '{path}' exceeds limit {max_depth}")]
    MaxDepthExceeded { path: String, max_depth: u32 },

    #[error("invalid canonical lowercase 64-hex BLAKE3 digest for {field}: '{value}'")]
    InvalidDigest { field: &'static str, value: String },

    #[error(
        "equivocation rejected for drv_id '{drv_id}': already mapped to '{existing_tree_id}', \
         cannot remap to '{conflicting_tree_id}'"
    )]
    Equivocation {
        drv_id: String,
        existing_tree_id: String,
        conflicting_tree_id: String,
    },

    #[error("commit-derivation tree index mapping count {mapping_count} exceeds limit {max_mappings}")]
    IndexCapacityExceeded {
        mapping_count: u64,
        max_mappings: u32,
    },

    #[error("invalid commit-derivation tree index schema: expected '{expected}', observed '{observed}'")]
    InvalidIndexSchema { expected: String, observed: String },

    #[error("commit-derivation tree store I/O error: {0}")]
    Io(String),
}

/// Normalized POSIX file permission class (timestamps, uid, gid, and umask are discarded).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CanonicalFileMode {
    Regular,
    Executable,
}

impl CanonicalFileMode {
    /// Normalize raw POSIX permission bits to either `0o644` or `0o755`.
    pub const fn from_posix_mode(mode_bits: u32) -> Self {
        if (mode_bits & POSIX_EXEC_MASK) != 0 {
            Self::Executable
        } else {
            Self::Regular
        }
    }

    /// Return the canonical POSIX permission bitmask (`0o644` or `0o755`).
    pub const fn as_posix_mode(self) -> u32 {
        match self {
            Self::Regular => CANONICAL_FILE_MODE_REGULAR,
            Self::Executable => CANONICAL_FILE_MODE_EXECUTABLE,
        }
    }

    /// Whether this canonical file mode is executable (`0o755`).
    pub const fn is_executable(self) -> bool {
        matches!(self, Self::Executable)
    }
}

/// Unnormalized source-tree entry payload supplied by callers or sandbox walks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceTreeEntryKind {
    File {
        bytes: Vec<u8>,
        mode_bits: u32,
    },
    FileDigest {
        content_blake3: String,
        size_bytes: u64,
        mode_bits: u32,
    },
    Symlink {
        target: String,
    },
    Directory,
}

/// Unnormalized source-tree entry before canonical path/mode/target normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceTreeEntry {
    pub path: String,
    pub kind: SourceTreeEntryKind,
}

impl SourceTreeEntry {
    /// Create a file entry from raw bytes and POSIX mode bits.
    pub fn file(path: impl Into<String>, bytes: impl Into<Vec<u8>>, mode_bits: u32) -> Self {
        Self {
            path: path.into(),
            kind: SourceTreeEntryKind::File {
                bytes: bytes.into(),
                mode_bits,
            },
        }
    }

    /// Create a file entry from an already-computed BLAKE3 content digest and byte length.
    pub fn file_digest(
        path: impl Into<String>,
        content_blake3: impl Into<String>,
        size_bytes: u64,
        mode_bits: u32,
    ) -> Self {
        Self {
            path: path.into(),
            kind: SourceTreeEntryKind::FileDigest {
                content_blake3: content_blake3.into(),
                size_bytes,
                mode_bits,
            },
        }
    }

    /// Create a symlink entry with its raw target string.
    pub fn symlink(path: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: SourceTreeEntryKind::Symlink { target: target.into() },
        }
    }

    /// Create an explicit empty directory entry.
    pub fn directory(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: SourceTreeEntryKind::Directory,
        }
    }
}

/// Normalized, canonical source-tree entry payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum CanonicalTreeEntryKind {
    File {
        content_blake3: String,
        size_bytes: u64,
        mode: CanonicalFileMode,
    },
    Symlink {
        target: String,
    },
    Directory,
}

/// Normalized, validated source-tree entry ordered lexicographically by `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanonicalTreeEntry {
    pub path: String,
    pub kind: CanonicalTreeEntryKind,
}

/// Deterministic canonical source-tree snapshot and its BLAKE3 `tree_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanonicalSourceTree {
    pub tree_id: String,
    pub entries: Vec<CanonicalTreeEntry>,
}

/// Outcome of recording a `drv_id -> tree_id` mapping in [`CommitDerivationTreeIndex`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeIndexRecordOutcome {
    Inserted,
    AlreadyRecorded,
}

/// Returns `true` iff `value` is a canonical 64-character lowercase hexadecimal BLAKE3 digest.
pub fn is_canonical_blake3_hex(value: &str) -> bool {
    if value.len() != BLAKE3_HEX_LEN_BYTES as usize {
        return false;
    }
    let is_valid = value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    debug_assert!(!is_valid || value.len() == 64);
    debug_assert!(!is_valid || !value.bytes().any(|byte| byte.is_ascii_uppercase()));
    is_valid
}

fn require_canonical_blake3(field: &'static str, value: &str) -> Result<(), CanonicalTreeError> {
    if !is_canonical_blake3_hex(value) {
        return Err(CanonicalTreeError::InvalidDigest {
            field,
            value: value.to_string(),
        });
    }
    debug_assert_eq!(value.len(), BLAKE3_HEX_LEN_BYTES as usize);
    debug_assert!(is_canonical_blake3_hex(value));
    Ok(())
}

/// Validate and normalize a source-tree relative path.
///
/// Rejects empty paths, absolute paths, `..` traversal components, NUL bytes,
/// backslashes, and paths exceeding [`MAX_CANONICAL_PATH_BYTES`]. Redundant
/// `.` segments and repeated `/` separators are collapsed so equivalent
/// relative paths normalize identically.
// r[impl mantle.derive_vcs.tree_hash]
pub fn normalize_relative_path(raw_path: &str) -> Result<String, CanonicalTreeError> {
    if raw_path.is_empty() {
        return Err(CanonicalTreeError::EmptyPath);
    }
    if raw_path.starts_with('/') {
        return Err(CanonicalTreeError::AbsolutePath {
            path: raw_path.to_string(),
        });
    }
    if raw_path.as_bytes().contains(&0) {
        return Err(CanonicalTreeError::InvalidPath {
            path: raw_path.to_string(),
            reason: "path must not contain NUL bytes".to_string(),
        });
    }
    if raw_path.contains('\\') {
        return Err(CanonicalTreeError::InvalidPath {
            path: raw_path.to_string(),
            reason: "path must use forward slashes, not backslashes".to_string(),
        });
    }

    let mut segments: Vec<&str> = Vec::with_capacity(8);
    for segment in raw_path.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(CanonicalTreeError::PathTraversal {
                path: raw_path.to_string(),
            });
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        return Err(CanonicalTreeError::EmptyPath);
    }

    let normalized = segments.join("/");
    let len_bytes = u64::try_from(normalized.len()).unwrap_or(u64::MAX);
    if len_bytes > u64::from(MAX_CANONICAL_PATH_BYTES) {
        return Err(CanonicalTreeError::PathTooLong {
            path: normalized,
            len_bytes,
            max_bytes: MAX_CANONICAL_PATH_BYTES,
        });
    }
    debug_assert!(!normalized.is_empty());
    debug_assert!(!normalized.starts_with('/'));
    Ok(normalized)
}

/// Validate and normalize a symbolic link target string.
///
/// Rejects empty targets, NUL bytes, and oversized targets. Collapses
/// consecutive `/` separators, removes redundant `.` segments, and strips
/// trailing `/` (except for a root target `"/"`). Relative `..` segments in
/// symlink targets are preserved verbatim.
// r[impl mantle.derive_vcs.tree_hash]
pub fn normalize_symlink_target(entry_path: &str, raw_target: &str) -> Result<String, CanonicalTreeError> {
    if raw_target.is_empty() {
        return Err(CanonicalTreeError::EmptySymlinkTarget {
            path: entry_path.to_string(),
        });
    }
    if raw_target.as_bytes().contains(&0) {
        return Err(CanonicalTreeError::InvalidSymlinkTarget {
            path: entry_path.to_string(),
            reason: "symlink target must not contain NUL bytes".to_string(),
        });
    }

    let is_absolute = raw_target.starts_with('/');
    let mut segments: Vec<&str> = Vec::with_capacity(8);
    for segment in raw_target.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        segments.push(segment);
    }

    let normalized = if is_absolute {
        if segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segments.join("/"))
        }
    } else if segments.is_empty() {
        ".".to_string()
    } else {
        segments.join("/")
    };

    let len_bytes = u64::try_from(normalized.len()).unwrap_or(u64::MAX);
    if len_bytes > u64::from(MAX_CANONICAL_SYMLINK_TARGET_BYTES) {
        return Err(CanonicalTreeError::SymlinkTargetTooLong {
            path: entry_path.to_string(),
            len_bytes,
            max_bytes: MAX_CANONICAL_SYMLINK_TARGET_BYTES,
        });
    }
    debug_assert!(!normalized.is_empty());
    debug_assert!(normalized.len() <= MAX_CANONICAL_SYMLINK_TARGET_BYTES as usize);
    Ok(normalized)
}

/// Normalize, validate, sort, and hash a collection of source-tree entries into
/// a deterministic canonical BLAKE3 `tree_id`.
// r[impl mantle.derive_vcs.tree_hash]
pub fn normalize_source_tree(entries: &[SourceTreeEntry]) -> Result<CanonicalSourceTree, CanonicalTreeError> {
    let entry_count = u64::try_from(entries.len()).unwrap_or(u64::MAX);
    if entry_count > u64::from(MAX_CANONICAL_TREE_ENTRIES) {
        return Err(CanonicalTreeError::TooManyEntries {
            entry_count,
            max_entries: MAX_CANONICAL_TREE_ENTRIES,
        });
    }

    let mut ordered: BTreeMap<String, CanonicalTreeEntryKind> = BTreeMap::new();
    for raw_entry in entries {
        let normalized_path = normalize_relative_path(&raw_entry.path)?;
        let canonical_kind = normalize_entry_kind(&normalized_path, &raw_entry.kind)?;
        if ordered.contains_key(&normalized_path) {
            return Err(CanonicalTreeError::DuplicatePath { path: normalized_path });
        }
        ordered.insert(normalized_path, canonical_kind);
    }

    validate_no_non_dir_prefix_conflicts(&ordered)?;

    let mut canonical_entries = Vec::with_capacity(ordered.len());
    for (path, kind) in ordered {
        canonical_entries.push(CanonicalTreeEntry { path, kind });
    }
    let tree_id = hash_canonical_entries(&canonical_entries)?;
    debug_assert_eq!(canonical_entries.len(), entries.len());
    debug_assert!(is_canonical_blake3_hex(&tree_id));
    Ok(CanonicalSourceTree {
        tree_id,
        entries: canonical_entries,
    })
}

fn normalize_entry_kind(
    normalized_path: &str,
    raw_kind: &SourceTreeEntryKind,
) -> Result<CanonicalTreeEntryKind, CanonicalTreeError> {
    debug_assert!(!normalized_path.is_empty());
    let canonical = match raw_kind {
        SourceTreeEntryKind::File { bytes, mode_bits } => {
            let content_blake3 = blake3::hash(bytes).to_hex().to_string();
            let size_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            CanonicalTreeEntryKind::File {
                content_blake3,
                size_bytes,
                mode: CanonicalFileMode::from_posix_mode(*mode_bits),
            }
        }
        SourceTreeEntryKind::FileDigest {
            content_blake3,
            size_bytes,
            mode_bits,
        } => {
            require_canonical_blake3("content_blake3", content_blake3)?;
            CanonicalTreeEntryKind::File {
                content_blake3: content_blake3.clone(),
                size_bytes: *size_bytes,
                mode: CanonicalFileMode::from_posix_mode(*mode_bits),
            }
        }
        SourceTreeEntryKind::Symlink { target } => CanonicalTreeEntryKind::Symlink {
            target: normalize_symlink_target(normalized_path, target)?,
        },
        SourceTreeEntryKind::Directory => CanonicalTreeEntryKind::Directory,
    };
    debug_assert!(matches!(
        canonical,
        CanonicalTreeEntryKind::File { .. } | CanonicalTreeEntryKind::Symlink { .. } | CanonicalTreeEntryKind::Directory
    ));
    Ok(canonical)
}

fn validate_no_non_dir_prefix_conflicts(
    ordered: &BTreeMap<String, CanonicalTreeEntryKind>,
) -> Result<(), CanonicalTreeError> {
    let mut non_dir_paths: BTreeSet<&str> = BTreeSet::new();
    for (path, kind) in ordered {
        for (byte_index, byte) in path.bytes().enumerate() {
            if byte != b'/' {
                continue;
            }
            let prefix = &path[..byte_index];
            if non_dir_paths.contains(prefix) {
                return Err(CanonicalTreeError::PathConflict {
                    path: path.clone(),
                    existing: prefix.to_string(),
                });
            }
        }
        if !matches!(kind, CanonicalTreeEntryKind::Directory) {
            non_dir_paths.insert(path.as_str());
        }
    }
    debug_assert!(non_dir_paths.len() <= ordered.len());
    debug_assert!(ordered.len() <= MAX_CANONICAL_TREE_ENTRIES as usize);
    Ok(())
}

/// Compute the deterministic domain-separated BLAKE3 `tree_id` over an already
/// canonicalized, strictly sorted slice of [`CanonicalTreeEntry`] records.
///
/// Fails closed if entries are unsorted, duplicated, contain invalid paths,
/// invalid symlink targets, or non-canonical BLAKE3 content digests.
// r[impl mantle.derive_vcs.tree_hash]
pub fn hash_canonical_entries(entries: &[CanonicalTreeEntry]) -> Result<String, CanonicalTreeError> {
    let entry_count = u64::try_from(entries.len()).unwrap_or(u64::MAX);
    if entry_count > u64::from(MAX_CANONICAL_TREE_ENTRIES) {
        return Err(CanonicalTreeError::TooManyEntries {
            entry_count,
            max_entries: MAX_CANONICAL_TREE_ENTRIES,
        });
    }

    let mut hasher = blake3::Hasher::new();
    hasher.update(CANONICAL_TREE_HASH_DOMAIN.as_bytes());
    hasher.update(&[0_u8]);
    hasher.update(&entry_count.to_le_bytes());

    let mut previous_path: Option<&str> = None;
    for entry in entries {
        let normalized_path = normalize_relative_path(&entry.path)?;
        if normalized_path != entry.path {
            return Err(CanonicalTreeError::InvalidPath {
                path: entry.path.clone(),
                reason: format!("path is not in canonical form '{normalized_path}'"),
            });
        }
        if let Some(prev) = previous_path {
            if prev == entry.path.as_str() {
                return Err(CanonicalTreeError::DuplicatePath {
                    path: entry.path.clone(),
                });
            }
            if prev > entry.path.as_str() {
                return Err(CanonicalTreeError::InvalidPath {
                    path: entry.path.clone(),
                    reason: format!("entries must be strictly sorted; '{prev}' preceded '{}'", entry.path),
                });
            }
        }
        hash_single_canonical_entry(&mut hasher, entry)?;
        previous_path = Some(entry.path.as_str());
    }

    let tree_id = hasher.finalize().to_hex().to_string();
    debug_assert_eq!(tree_id.len(), BLAKE3_HEX_LEN_BYTES as usize);
    debug_assert!(is_canonical_blake3_hex(&tree_id));
    Ok(tree_id)
}

fn hash_single_canonical_entry(
    hasher: &mut blake3::Hasher,
    entry: &CanonicalTreeEntry,
) -> Result<(), CanonicalTreeError> {
    debug_assert!(!entry.path.is_empty());
    update_len_prefixed(hasher, entry.path.as_bytes());
    match &entry.kind {
        CanonicalTreeEntryKind::File {
            content_blake3,
            size_bytes,
            mode,
        } => {
            require_canonical_blake3("content_blake3", content_blake3)?;
            hasher.update(b"F");
            hasher.update(&mode.as_posix_mode().to_le_bytes());
            hasher.update(&size_bytes.to_le_bytes());
            hasher.update(content_blake3.as_bytes());
        }
        CanonicalTreeEntryKind::Symlink { target } => {
            let normalized_target = normalize_symlink_target(&entry.path, target)?;
            if normalized_target != *target {
                return Err(CanonicalTreeError::InvalidSymlinkTarget {
                    path: entry.path.clone(),
                    reason: format!("symlink target is not in canonical form '{normalized_target}'"),
                });
            }
            hasher.update(b"L");
            hasher.update(&CANONICAL_SYMLINK_MODE.to_le_bytes());
            update_len_prefixed(hasher, target.as_bytes());
        }
        CanonicalTreeEntryKind::Directory => {
            hasher.update(b"D");
            hasher.update(&CANONICAL_DIR_MODE.to_le_bytes());
        }
    }
    debug_assert!(entry.path.len() <= MAX_CANONICAL_PATH_BYTES as usize);
    Ok(())
}

fn update_len_prefixed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    let byte_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    debug_assert_eq!(byte_len as usize, bytes.len());
    debug_assert!(byte_len <= u64::from(MAX_CANONICAL_SYMLINK_TARGET_BYTES));
    hasher.update(&byte_len.to_le_bytes());
    hasher.update(bytes);
}

/// Walk an on-disk directory tree iteratively (without following symlinks),
/// normalize paths/permissions/symlinks while discarding wall-clock timestamps,
/// and return its canonical BLAKE3 [`CanonicalSourceTree`].
// r[impl mantle.derive_vcs.tree_hash]
pub fn hash_directory_on_disk(root_dir: &Path) -> Result<CanonicalSourceTree, CanonicalTreeError> {
    let root_meta = std::fs::symlink_metadata(root_dir).map_err(|error| {
        CanonicalTreeError::Io(format!("reading root directory '{}': {error}", root_dir.display()))
    })?;
    if !root_meta.is_dir() {
        return Err(CanonicalTreeError::Io(format!(
            "source tree root '{}' is not a directory",
            root_dir.display()
        )));
    }

    let mut collected: Vec<SourceTreeEntry> = Vec::with_capacity(64);
    let mut dir_stack: Vec<(PathBuf, String, u32)> = Vec::with_capacity(16);
    dir_stack.push((root_dir.to_path_buf(), String::new(), 0_u32));

    while let Some((current_dir, rel_prefix, depth)) = dir_stack.pop() {
        if depth > MAX_DISK_WALK_DEPTH {
            return Err(CanonicalTreeError::MaxDepthExceeded {
                path: rel_prefix,
                max_depth: MAX_DISK_WALK_DEPTH,
            });
        }
        let child_count = visit_disk_directory(&current_dir, &rel_prefix, depth, &mut dir_stack, &mut collected)?;
        if child_count == 0 && !rel_prefix.is_empty() {
            push_bounded_entry(&mut collected, SourceTreeEntry::directory(rel_prefix))?;
        }
    }

    debug_assert!(dir_stack.is_empty());
    let tree = normalize_source_tree(&collected)?;
    debug_assert!(is_canonical_blake3_hex(&tree.tree_id));
    Ok(tree)
}

fn visit_disk_directory(
    current_dir: &Path,
    rel_prefix: &str,
    depth: u32,
    dir_stack: &mut Vec<(PathBuf, String, u32)>,
    collected: &mut Vec<SourceTreeEntry>,
) -> Result<u32, CanonicalTreeError> {
    let read_dir = std::fs::read_dir(current_dir).map_err(|error| {
        CanonicalTreeError::Io(format!("listing directory '{}': {error}", current_dir.display()))
    })?;
    let mut children: Vec<(String, PathBuf)> = Vec::with_capacity(16);
    for entry_result in read_dir {
        let dir_entry = entry_result.map_err(|error| {
            CanonicalTreeError::Io(format!("reading entry in '{}': {error}", current_dir.display()))
        })?;
        let file_name = dir_entry.file_name().into_string().map_err(|_| {
            CanonicalTreeError::InvalidPath {
                path: dir_entry.path().display().to_string(),
                reason: "entry name must be valid UTF-8".to_string(),
            }
        })?;
        let rel_path = if rel_prefix.is_empty() {
            file_name
        } else {
            format!("{rel_prefix}/{file_name}")
        };
        children.push((rel_path, dir_entry.path()));
    }
    children.sort_by(|left, right| left.0.cmp(&right.0));
    let child_count = u32::try_from(children.len()).unwrap_or(u32::MAX);
    for (rel_path, full_path) in children {
        let meta = std::fs::symlink_metadata(&full_path).map_err(|error| {
            CanonicalTreeError::Io(format!("stat '{}': {error}", full_path.display()))
        })?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            let target_os = std::fs::read_link(&full_path).map_err(|error| {
                CanonicalTreeError::Io(format!("read_link '{}': {error}", full_path.display()))
            })?;
            let target = target_os.into_os_string().into_string().map_err(|_| {
                CanonicalTreeError::InvalidSymlinkTarget {
                    path: rel_path.clone(),
                    reason: "symlink target must be valid UTF-8".to_string(),
                }
            })?;
            push_bounded_entry(collected, SourceTreeEntry::symlink(rel_path, target))?;
        } else if file_type.is_file() {
            let bytes = std::fs::read(&full_path).map_err(|error| {
                CanonicalTreeError::Io(format!("reading file '{}': {error}", full_path.display()))
            })?;
            let mode_bits = file_mode_bits(&meta);
            push_bounded_entry(collected, SourceTreeEntry::file(rel_path, bytes, mode_bits))?;
        } else if file_type.is_dir() {
            dir_stack.push((full_path, rel_path, depth.saturating_add(1)));
        } else {
            return Err(CanonicalTreeError::InvalidPath {
                path: rel_path,
                reason: "unsupported special filesystem entry (expected file, symlink, or directory)".to_string(),
            });
        }
    }
    debug_assert!(collected.len() <= MAX_CANONICAL_TREE_ENTRIES as usize);
    debug_assert!(depth <= MAX_DISK_WALK_DEPTH);
    Ok(child_count)
}

fn push_bounded_entry(
    collected: &mut Vec<SourceTreeEntry>,
    entry: SourceTreeEntry,
) -> Result<(), CanonicalTreeError> {
    let next_count = u64::try_from(collected.len()).unwrap_or(u64::MAX).saturating_add(1);
    if next_count > u64::from(MAX_CANONICAL_TREE_ENTRIES) {
        return Err(CanonicalTreeError::TooManyEntries {
            entry_count: next_count,
            max_entries: MAX_CANONICAL_TREE_ENTRIES,
        });
    }
    collected.push(entry);
    debug_assert!(!collected.is_empty());
    debug_assert!(collected.len() <= MAX_CANONICAL_TREE_ENTRIES as usize);
    Ok(())
}

#[cfg(unix)]
fn file_mode_bits(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode()
}

#[cfg(not(unix))]
fn file_mode_bits(_meta: &std::fs::Metadata) -> u32 {
    CANONICAL_FILE_MODE_REGULAR
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedCommitTreeIndex {
    schema: String,
    drv_to_tree: BTreeMap<String, String>,
}

/// In-memory and store-backed bidirectional index mapping commit derivation
/// identities (`drv_id`) to canonical BLAKE3 output trees (`tree_id`).
///
/// Enforces strict idempotency and fail-closed equivocation detection:
/// recording the same `(drv_id, tree_id)` pair is idempotent, while attempting
/// to bind an already-recorded `drv_id` to a different `tree_id` fails closed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitDerivationTreeIndex {
    drv_to_tree: BTreeMap<String, String>,
    tree_to_drvs: BTreeMap<String, BTreeSet<String>>,
}

impl CommitDerivationTreeIndex {
    /// Construct an empty commit-derivation tree index.
    pub fn new() -> Self {
        Self {
            drv_to_tree: BTreeMap::new(),
            tree_to_drvs: BTreeMap::new(),
        }
    }

    /// Canonical file path for persisting the index inside `state_dir`.
    pub fn file_path(state_dir: &Path) -> PathBuf {
        state_dir.join(COMMIT_TREE_INDEX_FILE_NAME)
    }

    /// Load a persisted index from `state_dir`, returning an empty index if the
    /// backing file does not yet exist. Fails closed on schema mismatch,
    /// malformed JSON, or invalid BLAKE3 digests.
    // r[impl mantle.derive_vcs.tree_hash]
    pub fn load(state_dir: &Path) -> Result<Self, CanonicalTreeError> {
        let path = Self::file_path(state_dir);
        let raw_json = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new());
            }
            Err(error) => {
                return Err(CanonicalTreeError::Io(format!("reading '{}': {error}", path.display())));
            }
        };
        let persisted: PersistedCommitTreeIndex = serde_json::from_str(&raw_json).map_err(|error| {
            CanonicalTreeError::Io(format!("parsing '{}': {error}", path.display()))
        })?;
        if persisted.schema != COMMIT_TREE_INDEX_SCHEMA {
            return Err(CanonicalTreeError::InvalidIndexSchema {
                expected: COMMIT_TREE_INDEX_SCHEMA.to_string(),
                observed: persisted.schema,
            });
        }
        let mut index = Self::new();
        for (drv_id, tree_id) in persisted.drv_to_tree {
            let _outcome = index.record(&drv_id, &tree_id)?;
        }
        debug_assert_eq!(index.drv_to_tree.len(), index.mapping_count() as usize);
        debug_assert!(index.tree_to_drvs.len() <= index.drv_to_tree.len());
        Ok(index)
    }

    /// Persist the index atomically to `state_dir`.
    // r[impl mantle.derive_vcs.tree_hash]
    pub fn save(&self, state_dir: &Path) -> Result<(), CanonicalTreeError> {
        std::fs::create_dir_all(state_dir).map_err(|error| {
            CanonicalTreeError::Io(format!("creating '{}': {error}", state_dir.display()))
        })?;
        let persisted = PersistedCommitTreeIndex {
            schema: COMMIT_TREE_INDEX_SCHEMA.to_string(),
            drv_to_tree: self.drv_to_tree.clone(),
        };
        let json_bytes = serde_json::to_vec_pretty(&persisted)
            .map_err(|error| CanonicalTreeError::Io(format!("serializing commit tree index: {error}")))?;
        let final_path = Self::file_path(state_dir);
        let tmp_path = state_dir.join(COMMIT_TREE_INDEX_TMP_FILE_NAME);
        std::fs::write(&tmp_path, &json_bytes).map_err(|error| {
            CanonicalTreeError::Io(format!("writing '{}': {error}", tmp_path.display()))
        })?;
        std::fs::rename(&tmp_path, &final_path).map_err(|error| {
            CanonicalTreeError::Io(format!(
                "renaming '{}' -> '{}': {error}",
                tmp_path.display(),
                final_path.display()
            ))
        })?;
        debug_assert!(!json_bytes.is_empty());
        debug_assert!(final_path.exists());
        Ok(())
    }

    /// Record a verified `drv_id -> tree_id` mapping.
    ///
    /// Returns [`TreeIndexRecordOutcome::AlreadyRecorded`] when the exact same
    /// mapping is already present, [`TreeIndexRecordOutcome::Inserted`] on new
    /// insertion, and [`CanonicalTreeError::Equivocation`] if `drv_id` was
    /// previously bound to a different `tree_id`.
    // r[impl mantle.derive_vcs.tree_hash]
    pub fn record(&mut self, drv_id: &str, tree_id: &str) -> Result<TreeIndexRecordOutcome, CanonicalTreeError> {
        require_canonical_blake3("drv_id", drv_id)?;
        require_canonical_blake3("tree_id", tree_id)?;

        if let Some(existing_tree_id) = self.drv_to_tree.get(drv_id) {
            if existing_tree_id == tree_id {
                return Ok(TreeIndexRecordOutcome::AlreadyRecorded);
            }
            return Err(CanonicalTreeError::Equivocation {
                drv_id: drv_id.to_string(),
                existing_tree_id: existing_tree_id.clone(),
                conflicting_tree_id: tree_id.to_string(),
            });
        }

        let next_count = u64::try_from(self.drv_to_tree.len()).unwrap_or(u64::MAX).saturating_add(1);
        if next_count > u64::from(MAX_COMMIT_TREE_INDEX_MAPPINGS) {
            return Err(CanonicalTreeError::IndexCapacityExceeded {
                mapping_count: next_count,
                max_mappings: MAX_COMMIT_TREE_INDEX_MAPPINGS,
            });
        }

        self.drv_to_tree.insert(drv_id.to_string(), tree_id.to_string());
        self.tree_to_drvs
            .entry(tree_id.to_string())
            .or_default()
            .insert(drv_id.to_string());
        debug_assert_eq!(self.drv_to_tree.get(drv_id).map(String::as_str), Some(tree_id));
        debug_assert!(self.tree_to_drvs.get(tree_id).is_some_and(|set| set.contains(drv_id)));
        Ok(TreeIndexRecordOutcome::Inserted)
    }

    /// Forward lookup: return the verified canonical `tree_id` for `drv_id`, if any.
    pub fn tree_id_for_drv(&self, drv_id: &str) -> Result<Option<&str>, CanonicalTreeError> {
        require_canonical_blake3("drv_id", drv_id)?;
        let found = self.drv_to_tree.get(drv_id).map(String::as_str);
        debug_assert!(found.is_none_or(is_canonical_blake3_hex));
        debug_assert!(self.drv_to_tree.len() <= MAX_COMMIT_TREE_INDEX_MAPPINGS as usize);
        Ok(found)
    }

    /// Reverse lookup: return all verified `drv_id`s (in sorted canonical order)
    /// that materialized to `tree_id`.
    pub fn drvs_for_tree(&self, tree_id: &str) -> Result<Vec<String>, CanonicalTreeError> {
        require_canonical_blake3("tree_id", tree_id)?;
        let Some(drvs) = self.tree_to_drvs.get(tree_id) else {
            return Ok(Vec::new());
        };
        let mut result = Vec::with_capacity(drvs.len());
        for drv in drvs {
            result.push(drv.clone());
        }
        debug_assert_eq!(result.len(), drvs.len());
        debug_assert!(result.iter().all(|drv| is_canonical_blake3_hex(drv)));
        Ok(result)
    }

    /// Return whether at least one verified derivation has materialized `tree_id`.
    pub fn has_tree(&self, tree_id: &str) -> Result<bool, CanonicalTreeError> {
        require_canonical_blake3("tree_id", tree_id)?;
        let is_present = self.tree_to_drvs.contains_key(tree_id);
        debug_assert!(!is_present || self.tree_to_drvs.get(tree_id).is_some_and(|set| !set.is_empty()));
        debug_assert!(self.tree_to_drvs.len() <= self.drv_to_tree.len());
        Ok(is_present)
    }

    /// Number of recorded `drv_id -> tree_id` mappings.
    pub fn mapping_count(&self) -> u32 {
        u32::try_from(self.drv_to_tree.len()).unwrap_or(u32::MAX)
    }

    /// Number of distinct canonical `tree_id`s indexed.
    pub fn tree_count(&self) -> u32 {
        u32::try_from(self.tree_to_drvs.len()).unwrap_or(u32::MAX)
    }

    /// Whether the index has zero recorded mappings.
    pub fn is_empty(&self) -> bool {
        self.drv_to_tree.is_empty()
    }

    /// Borrow the ordered forward `drv_id -> tree_id` map.
    pub fn entries(&self) -> &BTreeMap<String, String> {
        &self.drv_to_tree
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_digest(ch: char) -> String {
        ch.to_string().repeat(BLAKE3_HEX_LEN_BYTES as usize)
    }

    #[test]
    fn canonical_tree_hash_is_stable_across_insertion_order_and_mode_variants() {
        // r[verify mantle.derive_vcs.tree_hash]
        let first_entries = vec![
            SourceTreeEntry::file("src/lib.rs", b"pub fn answer() -> u32 { 42 }\n", 0o644),
            SourceTreeEntry::file("scripts/run.sh", b"#!/bin/sh\necho hi\n", 0o755),
            SourceTreeEntry::symlink("docs/latest", "./v1//readme.md/"),
            SourceTreeEntry::directory("empty_dir"),
        ];
        let reordered_entries = vec![
            SourceTreeEntry::directory("./empty_dir/"),
            SourceTreeEntry::symlink("./docs/./latest", "v1/readme.md"),
            SourceTreeEntry::file("scripts//run.sh", b"#!/bin/sh\necho hi\n", 0o711),
            SourceTreeEntry::file("./src/lib.rs", b"pub fn answer() -> u32 { 42 }\n", 0o600),
        ];

        let first = normalize_source_tree(&first_entries).expect("first tree must normalize");
        let second = normalize_source_tree(&reordered_entries).expect("reordered tree must normalize");

        assert_eq!(first.tree_id, second.tree_id);
        assert_eq!(first.entries, second.entries);
        assert!(is_canonical_blake3_hex(&first.tree_id));
        assert_eq!(
            first.entries.iter().map(|entry| entry.path.as_str()).collect::<Vec<_>>(),
            vec!["docs/latest", "empty_dir", "scripts/run.sh", "src/lib.rs"]
        );
        assert_eq!(hash_canonical_entries(&first.entries).expect("re-hash canonical"), first.tree_id);
    }

    #[test]
    fn canonical_tree_hash_changes_on_content_mode_or_symlink_target_change() {
        let base = normalize_source_tree(&[
            SourceTreeEntry::file("bin/tool", b"payload", 0o644),
            SourceTreeEntry::symlink("link", "bin/tool"),
        ])
        .expect("base tree");
        let exec_variant = normalize_source_tree(&[
            SourceTreeEntry::file("bin/tool", b"payload", 0o755),
            SourceTreeEntry::symlink("link", "bin/tool"),
        ])
        .expect("exec variant");
        let content_variant = normalize_source_tree(&[
            SourceTreeEntry::file("bin/tool", b"payload-2", 0o644),
            SourceTreeEntry::symlink("link", "bin/tool"),
        ])
        .expect("content variant");
        let symlink_variant = normalize_source_tree(&[
            SourceTreeEntry::file("bin/tool", b"payload", 0o644),
            SourceTreeEntry::symlink("link", "bin/other"),
        ])
        .expect("symlink variant");

        assert_ne!(base.tree_id, exec_variant.tree_id);
        assert_ne!(base.tree_id, content_variant.tree_id);
        assert_ne!(base.tree_id, symlink_variant.tree_id);
    }

    #[test]
    fn path_traversal_absolute_duplicate_and_prefix_conflicts_fail_closed() {
        assert_eq!(
            normalize_source_tree(&[SourceTreeEntry::file("../escape.txt", b"x", 0o644)]).unwrap_err(),
            CanonicalTreeError::PathTraversal {
                path: "../escape.txt".to_string(),
            }
        );
        assert_eq!(
            normalize_source_tree(&[SourceTreeEntry::file("src/../secret.txt", b"x", 0o644)]).unwrap_err(),
            CanonicalTreeError::PathTraversal {
                path: "src/../secret.txt".to_string(),
            }
        );
        assert_eq!(
            normalize_source_tree(&[SourceTreeEntry::file("/etc/passwd", b"x", 0o644)]).unwrap_err(),
            CanonicalTreeError::AbsolutePath {
                path: "/etc/passwd".to_string(),
            }
        );
        assert_eq!(
            normalize_source_tree(&[SourceTreeEntry::file("", b"x", 0o644)]).unwrap_err(),
            CanonicalTreeError::EmptyPath
        );
        assert_eq!(
            normalize_source_tree(&[SourceTreeEntry::file("./.", b"x", 0o644)]).unwrap_err(),
            CanonicalTreeError::EmptyPath
        );
        assert_eq!(
            normalize_source_tree(&[
                SourceTreeEntry::file("src/lib.rs", b"a", 0o644),
                SourceTreeEntry::file("./src//lib.rs", b"b", 0o644),
            ])
            .unwrap_err(),
            CanonicalTreeError::DuplicatePath {
                path: "src/lib.rs".to_string(),
            }
        );
        assert_eq!(
            normalize_source_tree(&[
                SourceTreeEntry::file("src", b"file-at-dir", 0o644),
                SourceTreeEntry::file("src/lib.rs", b"child", 0o644),
            ])
            .unwrap_err(),
            CanonicalTreeError::PathConflict {
                path: "src/lib.rs".to_string(),
                existing: "src".to_string(),
            }
        );
        assert_eq!(
            normalize_source_tree(&[SourceTreeEntry::symlink("bad_link", "")]).unwrap_err(),
            CanonicalTreeError::EmptySymlinkTarget {
                path: "bad_link".to_string(),
            }
        );
        assert!(matches!(
            normalize_source_tree(&[SourceTreeEntry::file("win\\path", b"x", 0o644)]).unwrap_err(),
            CanonicalTreeError::InvalidPath { .. }
        ));
    }

    #[test]
    fn disk_directory_hash_ignores_wall_clock_timestamps() {
        // r[verify mantle.derive_vcs.tree_hash]
        let dir_a = tempfile::tempdir().expect("tempdir a");
        let dir_b = tempfile::tempdir().expect("tempdir b");

        for (root, mtime_secs) in [(dir_a.path(), 1_700_000_000_i64), (dir_b.path(), 1_800_000_000_i64)] {
            std::fs::create_dir_all(root.join("src")).expect("create src");
            std::fs::create_dir_all(root.join("empty")).expect("create empty");
            let file_path = root.join("src/main.rs");
            std::fs::write(&file_path, b"fn main() {}\n").expect("write main.rs");
            filetime::set_file_mtime(&file_path, filetime::FileTime::from_unix_time(mtime_secs, 0))
                .expect("set file mtime");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let script = root.join("run.sh");
                std::fs::write(&script, b"#!/bin/sh\nexit 0\n").expect("write script");
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).expect("chmod script");
                std::os::unix::fs::symlink("src/main.rs", root.join("entry.rs")).expect("create symlink");
            }
        }

        let tree_a = hash_directory_on_disk(dir_a.path()).expect("hash dir a");
        let tree_b = hash_directory_on_disk(dir_b.path()).expect("hash dir b");

        assert_eq!(tree_a.tree_id, tree_b.tree_id);
        assert_eq!(tree_a.entries, tree_b.entries);
    }

    #[test]
    fn commit_derivation_tree_index_supports_reverse_lookup_idempotency_persistence_and_rejects_equivocation() {
        let tmp = tempfile::tempdir().expect("state tempdir");
        let drv_a = hex_digest('a');
        let drv_b = hex_digest('b');
        let tree_1 = hex_digest('1');
        let tree_2 = hex_digest('2');

        let mut index = CommitDerivationTreeIndex::load(tmp.path()).expect("missing file loads empty");
        assert!(index.is_empty());

        assert_eq!(index.record(&drv_a, &tree_1).expect("insert drv_a"), TreeIndexRecordOutcome::Inserted);
        assert_eq!(
            index.record(&drv_a, &tree_1).expect("idempotent re-insert"),
            TreeIndexRecordOutcome::AlreadyRecorded
        );
        assert_eq!(
            index.record(&drv_b, &tree_1).expect("converged drv_b -> tree_1"),
            TreeIndexRecordOutcome::Inserted
        );

        assert_eq!(index.tree_id_for_drv(&drv_a).expect("lookup drv_a"), Some(tree_1.as_str()));
        assert_eq!(index.drvs_for_tree(&tree_1).expect("reverse lookup tree_1"), vec![drv_a.clone(), drv_b.clone()]);
        assert!(index.has_tree(&tree_1).expect("has tree_1"));
        assert!(!index.has_tree(&tree_2).expect("does not have tree_2"));

        // Equivocation: same drv_id mapped to a different tree_id MUST fail closed.
        let equivocation = index.record(&drv_a, &tree_2).expect_err("equivocation must fail closed");
        assert_eq!(
            equivocation,
            CanonicalTreeError::Equivocation {
                drv_id: drv_a.clone(),
                existing_tree_id: tree_1.clone(),
                conflicting_tree_id: tree_2.clone(),
            }
        );
        assert_eq!(index.tree_id_for_drv(&drv_a).expect("original mapping intact"), Some(tree_1.as_str()));

        // Uppercase or malformed digests must fail closed.
        assert!(matches!(
            index.record(&"A".repeat(64), &tree_1).unwrap_err(),
            CanonicalTreeError::InvalidDigest { field: "drv_id", .. }
        ));
        assert!(matches!(
            index.record(&drv_a, "short").unwrap_err(),
            CanonicalTreeError::InvalidDigest { field: "tree_id", .. }
        ));

        // Round-trip save & load preserves forward and reverse lookups.
        index.save(tmp.path()).expect("save index");
        let reloaded = CommitDerivationTreeIndex::load(tmp.path()).expect("reload index");
        assert_eq!(reloaded, index);
        assert_eq!(reloaded.drvs_for_tree(&tree_1).expect("reloaded reverse lookup"), vec![drv_a, drv_b]);
        assert_eq!(reloaded.mapping_count(), 2);
        assert_eq!(reloaded.tree_count(), 1);
    }

    #[test]
    fn commit_derivation_tree_index_rejects_corrupt_persisted_schema_or_digest() {
        let tmp = tempfile::tempdir().expect("state tempdir");
        let path = CommitDerivationTreeIndex::file_path(tmp.path());

        std::fs::write(&path, r#"{"schema":"wrong-schema","drv_to_tree":{}}"#).expect("write wrong schema");
        assert!(matches!(
            CommitDerivationTreeIndex::load(tmp.path()).unwrap_err(),
            CanonicalTreeError::InvalidIndexSchema { .. }
        ));

        let bad_digest_json = format!(
            r#"{{"schema":"{COMMIT_TREE_INDEX_SCHEMA}","drv_to_tree":{{"{}":"NOT-HEX"}}}}"#,
            hex_digest('a')
        );
        std::fs::write(&path, bad_digest_json).expect("write bad digest");
        assert!(matches!(
            CommitDerivationTreeIndex::load(tmp.path()).unwrap_err(),
            CanonicalTreeError::InvalidDigest { field: "tree_id", .. }
        ));
    }
}
