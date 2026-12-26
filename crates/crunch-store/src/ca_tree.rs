//! Immutable content-addressed `tree://<blake3>` source snapshots.
//!
//! Provides deterministic BLAKE3 Merkle-directory snapshots with domain-separated
//! file blobs and canonical manifests, fail-closed verified atomic materialization
//! into disposable local directories, and offline bit-for-bit directory verification.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

/// Stable manifest schema identifier for CA tree snapshots.
pub const CA_TREE_MANIFEST_SCHEMA: &str = "mantle.ca-tree-snapshot.v1";
/// Domain-separation prefix for canonical tree root hashing and CAS manifest wire framing.
pub const CA_TREE_ROOT_DOMAIN: &[u8] = b"mantle.ca-tree.v1\0";
/// Domain-separation prefix for file blob hashing and CAS blob wire framing.
pub const CA_TREE_BLOB_DOMAIN: &[u8] = b"mantle.ca-tree-blob.v1\0";
/// Required length of a canonical lowercase hexadecimal BLAKE3 digest.
pub const CA_TREE_BLAKE3_HEX_LEN: usize = 64;
/// Maximum number of entries admitted in a single CA tree snapshot.
pub const MAX_CA_TREE_ENTRIES: usize = 1_048_576;
/// Maximum directory depth allowed when walking a tree on disk.
pub const MAX_CA_TREE_WALK_DEPTH: u32 = 256;
/// Maximum byte length of a relative entry path.
pub const MAX_CA_TREE_PATH_BYTES: usize = 4_096;
/// Maximum byte length of a symlink target string.
pub const MAX_CA_TREE_SYMLINK_TARGET_BYTES: usize = 4_096;
/// Maximum byte size of a single file blob admitted into a CA tree snapshot (64 MiB).
pub const MAX_CA_TREE_FILE_BYTES: u64 = 64 * 1024 * 1024;

const VCS_EXCLUDED_NAMES: [&str; 4] = [".git", ".jj", "target", ".direnv"];
const STREAM_HASH_CHUNK_BYTES: usize = 64 * 1024;
const POSIX_EXEC_MASK: u32 = 0o111;
const POSIX_FILE_MODE_REGULAR: u32 = 0o644;
const POSIX_FILE_MODE_EXECUTABLE: u32 = 0o755;

const _: () = assert!(CA_TREE_BLAKE3_HEX_LEN == 64);
const _: () = assert!(MAX_CA_TREE_ENTRIES > 0);
const _: () = assert!(MAX_CA_TREE_WALK_DEPTH > 0);

/// Result alias for CA tree snapshot and verification operations.
pub type CaTreeResult<T> = Result<T, CaTreeError>;

/// Fail-closed errors for CA `tree://<blake3>` snapshots, verification, and materialization.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CaTreeError {
    #[error("invalid tree reference '{raw}': {reason}")]
    InvalidTreeRef { raw: String, reason: String },

    #[error("invalid CA tree entry path '{path}': {reason}")]
    InvalidPath { path: String, reason: String },

    #[error("CA tree entry path contains forbidden traversal segment '..': '{path}'")]
    PathTraversal { path: String },

    #[error("CA tree symlink at '{path}' -> '{target}' escapes tree root: {reason}")]
    SymlinkEscape {
        path: String,
        target: String,
        reason: String,
    },

    #[error("invalid canonical 64-hex BLAKE3 digest for {field}: '{value}'")]
    InvalidDigest { field: &'static str, value: String },

    #[error("invalid CA tree manifest schema: expected '{expected}', observed '{observed}'")]
    InvalidSchema { expected: String, observed: String },

    #[error("CA tree manifest root digest mismatch: expected '{expected}', computed '{actual}'")]
    ManifestRootMismatch { expected: String, actual: String },

    #[error("CA tree manifest invariant violation: {reason}")]
    ManifestInvariant { reason: String },

    #[error("CA tree blob digest mismatch for '{path}': expected '{expected}', observed '{actual}'")]
    BlobDigestMismatch {
        path: String,
        expected: String,
        actual: String,
    },

    #[error("CA tree blob for '{path}' is missing required domain-separation prefix")]
    BlobDomainMismatch { path: String },

    #[error("CA tree blob size mismatch for '{path}': expected {expected} bytes, observed {actual} bytes")]
    BlobSizeMismatch { path: String, expected: u64, actual: u64 },

    #[error("CA tree entry count {count} exceeds limit {max}")]
    TooManyEntries { count: usize, max: usize },

    #[error("CA tree walk depth at '{path}' exceeds limit {max_depth}")]
    MaxDepthExceeded { path: String, max_depth: u32 },

    #[error("CA tree file '{path}' size {size_bytes} exceeds limit {max_bytes}")]
    FileTooLarge {
        path: String,
        size_bytes: u64,
        max_bytes: u64,
    },

    #[error("CA tree manifest serialization error: {0}")]
    Serialization(String),

    #[error("fetching CA tree blob '{blob_blake3}': {reason}")]
    FetchBlob { blob_blake3: String, reason: String },

    #[error("CA tree filesystem I/O error: {0}")]
    Io(String),
}

/// Entry kind within a canonical CA tree manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaTreeEntryKind {
    File,
    Executable,
    Symlink,
}

/// Canonical entry within a [`CaTreeManifest`], sorted by relative UTF-8 `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaTreeEntry {
    pub path: String,
    pub kind: CaTreeEntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symlink_target: Option<String>,
    pub size_bytes: u64,
}

/// Deterministic content-addressed Merkle-directory manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaTreeManifest {
    pub schema: String,
    pub root_blake3: String,
    pub entry_count: usize,
    pub total_bytes: u64,
    pub entries: Vec<CaTreeEntry>,
}

/// Summary statistics emitted by [`materialize_tree_verified`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializeStats {
    pub root_blake3: String,
    pub entry_count: usize,
    pub files_written: usize,
    pub symlinks_created: usize,
    pub total_bytes: u64,
}

/// Return `true` iff `value` is a strict 64-character lowercase hexadecimal BLAKE3 digest.
#[must_use]
pub fn is_valid_blake3_hex(value: &str) -> bool {
    let is_valid = value.len() == CA_TREE_BLAKE3_HEX_LEN
        && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    debug_assert!(!is_valid || value.len() == CA_TREE_BLAKE3_HEX_LEN);
    is_valid
}

/// Parse a CA tree reference in `tree://<64-hex>`, `b3:<64-hex>`, or raw `<64-hex>` form.
///
/// Validates strict 64-character lowercase hexadecimal BLAKE3 encoding and returns the bare hex.
pub fn parse_tree_ref(raw: &str) -> CaTreeResult<String> {
    let candidate = if let Some(rest) = raw.strip_prefix("tree://") {
        rest
    } else if let Some(rest) = raw.strip_prefix("b3:") {
        rest
    } else {
        raw
    };

    if !is_valid_blake3_hex(candidate) {
        return Err(CaTreeError::InvalidTreeRef {
            raw: raw.to_string(),
            reason: "expected strict 64-char lowercase hex BLAKE3 digest (raw, b3:<hex>, or tree://<hex>)".to_string(),
        });
    }
    debug_assert_eq!(candidate.len(), CA_TREE_BLAKE3_HEX_LEN);
    Ok(candidate.to_string())
}

/// Strictly validate a relative CA tree entry path.
///
/// Rejects empty paths, leading/trailing `/`, `..` or `.` segments, NUL bytes,
/// backslashes, empty segments (`//`), and paths exceeding [`MAX_CA_TREE_PATH_BYTES`].
pub fn validate_ca_tree_path(path: &str) -> CaTreeResult<()> {
    if path.is_empty() {
        return Err(CaTreeError::InvalidPath {
            path: path.to_string(),
            reason: "path must not be empty".to_string(),
        });
    }
    if path.len() > MAX_CA_TREE_PATH_BYTES {
        return Err(CaTreeError::InvalidPath {
            path: path.to_string(),
            reason: format!("path length {} exceeds limit {MAX_CA_TREE_PATH_BYTES}", path.len()),
        });
    }
    if path.starts_with('/') {
        return Err(CaTreeError::InvalidPath {
            path: path.to_string(),
            reason: "path must be strictly relative (no leading '/')".to_string(),
        });
    }
    if path.ends_with('/') {
        return Err(CaTreeError::InvalidPath {
            path: path.to_string(),
            reason: "path must not have a trailing '/'".to_string(),
        });
    }
    if path.as_bytes().contains(&0) {
        return Err(CaTreeError::InvalidPath {
            path: path.to_string(),
            reason: "path must not contain NUL bytes".to_string(),
        });
    }
    if path.contains('\\') {
        return Err(CaTreeError::InvalidPath {
            path: path.to_string(),
            reason: "path must use forward slashes, not backslashes".to_string(),
        });
    }
    for segment in path.split('/') {
        if segment == ".." {
            return Err(CaTreeError::PathTraversal { path: path.to_string() });
        }
        if segment.is_empty() || segment == "." {
            return Err(CaTreeError::InvalidPath {
                path: path.to_string(),
                reason: "path must not contain empty or '.' segments".to_string(),
            });
        }
    }
    debug_assert!(!path.starts_with('/'));
    Ok(())
}

/// Validate that a symlink target stays confined within the CA tree root.
///
/// Rejects empty targets, NUL bytes, backslashes, absolute targets, oversized targets,
/// and relative targets whose `..` hops escape above the root directory.
pub fn validate_symlink_target_confined(entry_path: &str, target: &str) -> CaTreeResult<()> {
    validate_ca_tree_path(entry_path)?;
    if target.is_empty() {
        return Err(CaTreeError::SymlinkEscape {
            path: entry_path.to_string(),
            target: target.to_string(),
            reason: "symlink target must not be empty".to_string(),
        });
    }
    if target.len() > MAX_CA_TREE_SYMLINK_TARGET_BYTES {
        return Err(CaTreeError::SymlinkEscape {
            path: entry_path.to_string(),
            target: target.to_string(),
            reason: format!("symlink target length {} exceeds limit {MAX_CA_TREE_SYMLINK_TARGET_BYTES}", target.len()),
        });
    }
    if target.as_bytes().contains(&0) {
        return Err(CaTreeError::SymlinkEscape {
            path: entry_path.to_string(),
            target: target.to_string(),
            reason: "symlink target must not contain NUL bytes".to_string(),
        });
    }
    if target.contains('\\') {
        return Err(CaTreeError::SymlinkEscape {
            path: entry_path.to_string(),
            target: target.to_string(),
            reason: "symlink target must not contain backslashes".to_string(),
        });
    }
    if target.starts_with('/') {
        return Err(CaTreeError::SymlinkEscape {
            path: entry_path.to_string(),
            target: target.to_string(),
            reason: "absolute symlink targets are forbidden".to_string(),
        });
    }

    let mut depth_stack: Vec<&str> = Vec::with_capacity(16);
    let mut entry_segments = entry_path.split('/').peekable();
    while let Some(seg) = entry_segments.next() {
        if entry_segments.peek().is_some() {
            depth_stack.push(seg);
        }
    }

    for seg in target.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if depth_stack.pop().is_none() {
                return Err(CaTreeError::SymlinkEscape {
                    path: entry_path.to_string(),
                    target: target.to_string(),
                    reason: "relative symlink escapes tree root".to_string(),
                });
            }
        } else {
            depth_stack.push(seg);
        }
    }
    debug_assert!(!target.starts_with('/'));
    Ok(())
}

/// Compute the domain-separated BLAKE3 digest for raw file bytes without copying the file.
#[must_use]
pub fn compute_blob_blake3(raw_bytes: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(CA_TREE_BLOB_DOMAIN);
    hasher.update(raw_bytes);
    let hex = hasher.finalize().to_hex().to_string();
    debug_assert!(is_valid_blake3_hex(&hex));
    hex
}

/// Encode raw file bytes into a domain-separated CAS blob object `(blob_blake3, cas_bytes)`.
///
/// `blake3::hash(&cas_bytes)` equals `blob_blake3`, making the object directly addressable
/// via `/v1/cas/objects/<blob_blake3>` with domain separation from tree manifests.
#[must_use]
pub fn encode_blob_object(raw_bytes: &[u8]) -> (String, Vec<u8>) {
    let mut framed = Vec::with_capacity(CA_TREE_BLOB_DOMAIN.len().saturating_add(raw_bytes.len()));
    framed.extend_from_slice(CA_TREE_BLOB_DOMAIN);
    framed.extend_from_slice(raw_bytes);
    let digest = blake3::hash(&framed).to_hex().to_string();
    debug_assert!(is_valid_blake3_hex(&digest));
    (digest, framed)
}

/// Verify a CAS blob's BLAKE3 digest, domain prefix, and payload byte length, returning raw bytes.
pub fn decode_and_verify_blob_object<'a>(
    path: &str,
    expected_blob_blake3: &str,
    expected_size_bytes: u64,
    cas_bytes: &'a [u8],
) -> CaTreeResult<&'a [u8]> {
    if !is_valid_blake3_hex(expected_blob_blake3) {
        return Err(CaTreeError::InvalidDigest {
            field: "blob_blake3",
            value: expected_blob_blake3.to_string(),
        });
    }
    let actual = blake3::hash(cas_bytes).to_hex().to_string();
    if actual != expected_blob_blake3 {
        return Err(CaTreeError::BlobDigestMismatch {
            path: path.to_string(),
            expected: expected_blob_blake3.to_string(),
            actual,
        });
    }
    let Some(raw) = cas_bytes.strip_prefix(CA_TREE_BLOB_DOMAIN) else {
        return Err(CaTreeError::BlobDomainMismatch { path: path.to_string() });
    };
    let actual_size = u64::try_from(raw.len()).unwrap_or(u64::MAX);
    if actual_size != expected_size_bytes {
        return Err(CaTreeError::BlobSizeMismatch {
            path: path.to_string(),
            expected: expected_size_bytes,
            actual: actual_size,
        });
    }
    debug_assert_eq!(actual_size, expected_size_bytes);
    Ok(raw)
}

/// Validate a canonically sorted slice of entries and compute `(root_blake3, manifest_wire_bytes)`.
///
/// `manifest_wire_bytes = "mantle.ca-tree.v1\0" || canonical_entries_json` and
/// `root_blake3 = blake3(manifest_wire_bytes)`.
pub fn compute_manifest_root_and_wire(entries: &[CaTreeEntry]) -> CaTreeResult<(String, Vec<u8>)> {
    let _total_bytes = validate_canonical_entries(entries)?;
    let canonical_json = serde_json::to_vec(entries).map_err(|err| CaTreeError::Serialization(err.to_string()))?;
    let mut wire = Vec::with_capacity(CA_TREE_ROOT_DOMAIN.len().saturating_add(canonical_json.len()));
    wire.extend_from_slice(CA_TREE_ROOT_DOMAIN);
    wire.extend_from_slice(&canonical_json);
    let root_blake3 = blake3::hash(&wire).to_hex().to_string();
    debug_assert!(is_valid_blake3_hex(&root_blake3));
    Ok((root_blake3, wire))
}

/// Validate a manifest and encode its CAS wire object `(root_blake3, wire_bytes)`.
pub fn encode_manifest_object(manifest: &CaTreeManifest) -> CaTreeResult<(String, Vec<u8>)> {
    let expected_root = validate_manifest(manifest, &manifest.root_blake3)?;
    let (root_blake3, wire) = compute_manifest_root_and_wire(&manifest.entries)?;
    if root_blake3 != expected_root {
        return Err(CaTreeError::ManifestRootMismatch {
            expected: expected_root,
            actual: root_blake3,
        });
    }
    debug_assert_eq!(root_blake3, manifest.root_blake3);
    Ok((root_blake3, wire))
}

/// Verify and decode a CAS manifest wire object against `expected_root`.
pub fn decode_manifest_object(expected_root: &str, cas_bytes: &[u8]) -> CaTreeResult<CaTreeManifest> {
    let expected_hex = parse_tree_ref(expected_root)?;
    let actual_wire_digest = blake3::hash(cas_bytes).to_hex().to_string();
    if actual_wire_digest != expected_hex {
        return Err(CaTreeError::ManifestRootMismatch {
            expected: expected_hex,
            actual: actual_wire_digest,
        });
    }
    let Some(json_bytes) = cas_bytes.strip_prefix(CA_TREE_ROOT_DOMAIN) else {
        return Err(CaTreeError::ManifestInvariant {
            reason: "manifest object missing domain-separation prefix".to_string(),
        });
    };
    let entries: Vec<CaTreeEntry> = serde_json::from_slice(json_bytes)
        .map_err(|err| CaTreeError::Serialization(format!("decoding manifest entries JSON: {err}")))?;
    let total_bytes = validate_canonical_entries(&entries)?;
    let (recomputed_root, _) = compute_manifest_root_and_wire(&entries)?;
    if recomputed_root != expected_hex {
        return Err(CaTreeError::ManifestRootMismatch {
            expected: expected_hex,
            actual: recomputed_root,
        });
    }
    let manifest = CaTreeManifest {
        schema: CA_TREE_MANIFEST_SCHEMA.to_string(),
        root_blake3: expected_hex,
        entry_count: entries.len(),
        total_bytes,
        entries,
    };
    debug_assert_eq!(manifest.entry_count, manifest.entries.len());
    Ok(manifest)
}

/// Validate every structural and cryptographic invariant of `manifest` against `expected_root`.
pub fn validate_manifest(manifest: &CaTreeManifest, expected_root: &str) -> CaTreeResult<String> {
    let expected_hex = parse_tree_ref(expected_root)?;
    if manifest.schema != CA_TREE_MANIFEST_SCHEMA {
        return Err(CaTreeError::InvalidSchema {
            expected: CA_TREE_MANIFEST_SCHEMA.to_string(),
            observed: manifest.schema.clone(),
        });
    }
    if manifest.entry_count != manifest.entries.len() {
        return Err(CaTreeError::ManifestInvariant {
            reason: format!(
                "entry_count {} does not match entries.len() {}",
                manifest.entry_count,
                manifest.entries.len()
            ),
        });
    }
    if manifest.root_blake3 != expected_hex {
        return Err(CaTreeError::ManifestRootMismatch {
            expected: expected_hex,
            actual: manifest.root_blake3.clone(),
        });
    }
    let computed_total_bytes = validate_canonical_entries(&manifest.entries)?;
    if manifest.total_bytes != computed_total_bytes {
        return Err(CaTreeError::ManifestInvariant {
            reason: format!(
                "total_bytes {} does not match summed entry sizes {computed_total_bytes}",
                manifest.total_bytes
            ),
        });
    }
    let (computed_root, _) = compute_manifest_root_and_wire(&manifest.entries)?;
    if computed_root != expected_hex {
        return Err(CaTreeError::ManifestRootMismatch {
            expected: expected_hex,
            actual: computed_root,
        });
    }
    debug_assert_eq!(computed_root, expected_hex);
    Ok(expected_hex)
}

fn validate_canonical_entries(entries: &[CaTreeEntry]) -> CaTreeResult<u64> {
    if entries.len() > MAX_CA_TREE_ENTRIES {
        return Err(CaTreeError::TooManyEntries {
            count: entries.len(),
            max: MAX_CA_TREE_ENTRIES,
        });
    }

    let mut previous_path: Option<&str> = None;
    let mut seen_paths: BTreeSet<&str> = BTreeSet::new();
    let mut total_bytes: u64 = 0;

    for entry in entries {
        validate_ca_tree_path(&entry.path)?;
        if let Some(prev) = previous_path {
            if prev == entry.path.as_str() {
                return Err(CaTreeError::ManifestInvariant {
                    reason: format!("duplicate entry path '{}'", entry.path),
                });
            }
            if prev > entry.path.as_str() {
                return Err(CaTreeError::ManifestInvariant {
                    reason: format!("entries not strictly sorted: '{prev}' preceded '{}'", entry.path),
                });
            }
        }
        validate_no_parent_prefix_collision(&entry.path, &seen_paths)?;
        validate_single_entry_payload(entry)?;

        total_bytes = total_bytes.checked_add(entry.size_bytes).ok_or_else(|| CaTreeError::ManifestInvariant {
            reason: "total_bytes overflow".to_string(),
        })?;
        seen_paths.insert(entry.path.as_str());
        previous_path = Some(entry.path.as_str());
    }

    debug_assert_eq!(seen_paths.len(), entries.len());
    Ok(total_bytes)
}

fn validate_no_parent_prefix_collision(path: &str, seen_paths: &BTreeSet<&str>) -> CaTreeResult<()> {
    for (idx, byte) in path.bytes().enumerate() {
        if byte == b'/' {
            let prefix = &path[..idx];
            if seen_paths.contains(prefix) {
                return Err(CaTreeError::ManifestInvariant {
                    reason: format!("entry '{path}' conflicts with existing non-directory prefix '{prefix}'"),
                });
            }
        }
    }
    Ok(())
}

fn validate_single_entry_payload(entry: &CaTreeEntry) -> CaTreeResult<()> {
    match entry.kind {
        CaTreeEntryKind::File | CaTreeEntryKind::Executable => {
            if entry.symlink_target.is_some() {
                return Err(CaTreeError::ManifestInvariant {
                    reason: format!("file entry '{}' must not carry symlink_target", entry.path),
                });
            }
            let Some(blob_blake3) = entry.blob_blake3.as_deref() else {
                return Err(CaTreeError::ManifestInvariant {
                    reason: format!("file entry '{}' is missing blob_blake3", entry.path),
                });
            };
            if !is_valid_blake3_hex(blob_blake3) {
                return Err(CaTreeError::InvalidDigest {
                    field: "blob_blake3",
                    value: blob_blake3.to_string(),
                });
            }
            if entry.size_bytes > MAX_CA_TREE_FILE_BYTES {
                return Err(CaTreeError::FileTooLarge {
                    path: entry.path.clone(),
                    size_bytes: entry.size_bytes,
                    max_bytes: MAX_CA_TREE_FILE_BYTES,
                });
            }
        }
        CaTreeEntryKind::Symlink => {
            if entry.blob_blake3.is_some() {
                return Err(CaTreeError::ManifestInvariant {
                    reason: format!("symlink entry '{}' must not carry blob_blake3", entry.path),
                });
            }
            let Some(target) = entry.symlink_target.as_deref() else {
                return Err(CaTreeError::ManifestInvariant {
                    reason: format!("symlink entry '{}' is missing symlink_target", entry.path),
                });
            };
            validate_symlink_target_confined(&entry.path, target)?;
            let target_len = u64::try_from(target.len()).unwrap_or(u64::MAX);
            if entry.size_bytes != target_len {
                return Err(CaTreeError::ManifestInvariant {
                    reason: format!(
                        "symlink entry '{}' size_bytes {} does not match target length {target_len}",
                        entry.path, entry.size_bytes
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Deduplicated CAS blob pair `(blob_blake3, cas_bytes)` ready for `/v1/cas/objects/<blob_blake3>`
/// upload.
pub type CaTreeBlobEntry = (String, Vec<u8>);

/// Directory snapshot output containing the canonical manifest and deduplicated CAS blobs.
pub type CaTreeSnapshot = (CaTreeManifest, Vec<CaTreeBlobEntry>);

/// Walk `root` deterministically and produce a [`CaTreeManifest`] plus deduplicated CAS blobs.
///
/// When `exclude_vcs` is `true`, entries named `.git`, `.jj`, `target`, and `.direnv` are skipped.
/// Returns `(manifest, unique_blobs)` where each `(blob_blake3, cas_bytes)` pair is ready for
/// `/v1/cas/objects/<blob_blake3>` upload.
pub fn snapshot_directory(root: &Path, exclude_vcs: bool) -> CaTreeResult<CaTreeSnapshot> {
    let root_meta = fs::symlink_metadata(root)
        .map_err(|err| CaTreeError::Io(format!("stat snapshot root '{}': {err}", root.display())))?;
    if !root_meta.is_dir() {
        return Err(CaTreeError::Io(format!("snapshot root '{}' is not a directory", root.display())));
    }

    let mut entries: Vec<CaTreeEntry> = Vec::with_capacity(64);
    let mut blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut dir_stack: Vec<(PathBuf, String, u32)> = Vec::with_capacity(16);
    dir_stack.push((root.to_path_buf(), String::new(), 0_u32));

    while let Some((current_dir, rel_prefix, depth)) = dir_stack.pop() {
        if depth > MAX_CA_TREE_WALK_DEPTH {
            return Err(CaTreeError::MaxDepthExceeded {
                path: rel_prefix,
                max_depth: MAX_CA_TREE_WALK_DEPTH,
            });
        }
        visit_snapshot_dir(&current_dir, &rel_prefix, depth, exclude_vcs, &mut dir_stack, &mut entries, &mut blobs)?;
    }

    entries.sort_by(|left, right| left.path.cmp(&right.path));
    let total_bytes = validate_canonical_entries(&entries)?;
    let (root_blake3, _) = compute_manifest_root_and_wire(&entries)?;

    let manifest = CaTreeManifest {
        schema: CA_TREE_MANIFEST_SCHEMA.to_string(),
        root_blake3,
        entry_count: entries.len(),
        total_bytes,
        entries,
    };
    let unique_blobs: Vec<(String, Vec<u8>)> = blobs.into_iter().collect();
    debug_assert_eq!(manifest.entry_count, manifest.entries.len());
    Ok((manifest, unique_blobs))
}

fn is_excluded_vcs_name(name: &str) -> bool {
    VCS_EXCLUDED_NAMES.contains(&name)
}

fn visit_snapshot_dir(
    current_dir: &Path,
    rel_prefix: &str,
    depth: u32,
    exclude_vcs: bool,
    dir_stack: &mut Vec<(PathBuf, String, u32)>,
    entries: &mut Vec<CaTreeEntry>,
    blobs: &mut BTreeMap<String, Vec<u8>>,
) -> CaTreeResult<()> {
    let children = read_sorted_dir_children(current_dir, rel_prefix, exclude_vcs)?;
    for (rel_path, full_path) in children {
        let meta = fs::symlink_metadata(&full_path)
            .map_err(|err| CaTreeError::Io(format!("stat '{}': {err}", full_path.display())))?;
        let file_type = meta.file_type();
        if file_type.is_dir() {
            dir_stack.push((full_path, rel_path, depth.saturating_add(1)));
            continue;
        }
        if entries.len() >= MAX_CA_TREE_ENTRIES {
            return Err(CaTreeError::TooManyEntries {
                count: entries.len().saturating_add(1),
                max: MAX_CA_TREE_ENTRIES,
            });
        }
        if file_type.is_symlink() {
            let entry = read_symlink_entry(&rel_path, &full_path)?;
            entries.push(entry);
        } else if file_type.is_file() {
            let (entry, blob_pair) = read_file_entry(&rel_path, &full_path, &meta)?;
            blobs.entry(blob_pair.0).or_insert(blob_pair.1);
            entries.push(entry);
        } else {
            return Err(CaTreeError::InvalidPath {
                path: rel_path,
                reason: "unsupported special filesystem entry (expected file, symlink, or directory)".to_string(),
            });
        }
    }
    Ok(())
}

fn read_sorted_dir_children(
    current_dir: &Path,
    rel_prefix: &str,
    exclude_vcs: bool,
) -> CaTreeResult<Vec<(String, PathBuf)>> {
    let read_dir = fs::read_dir(current_dir)
        .map_err(|err| CaTreeError::Io(format!("listing directory '{}': {err}", current_dir.display())))?;
    let mut children: Vec<(String, PathBuf)> = Vec::with_capacity(16);
    for item in read_dir {
        let dir_entry =
            item.map_err(|err| CaTreeError::Io(format!("reading entry in '{}': {err}", current_dir.display())))?;
        let file_name = dir_entry.file_name().into_string().map_err(|_| CaTreeError::InvalidPath {
            path: dir_entry.path().display().to_string(),
            reason: "entry name must be valid UTF-8".to_string(),
        })?;
        if exclude_vcs && is_excluded_vcs_name(&file_name) {
            continue;
        }
        let rel_path = if rel_prefix.is_empty() {
            file_name
        } else {
            format!("{rel_prefix}/{file_name}")
        };
        validate_ca_tree_path(&rel_path)?;
        children.push((rel_path, dir_entry.path()));
    }
    children.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(children)
}

fn read_symlink_entry(rel_path: &str, full_path: &Path) -> CaTreeResult<CaTreeEntry> {
    let target_os = fs::read_link(full_path)
        .map_err(|err| CaTreeError::Io(format!("read_link '{}': {err}", full_path.display())))?;
    let target = target_os.into_os_string().into_string().map_err(|_| CaTreeError::SymlinkEscape {
        path: rel_path.to_string(),
        target: "<non-utf8>".to_string(),
        reason: "symlink target must be valid UTF-8".to_string(),
    })?;
    validate_symlink_target_confined(rel_path, &target)?;
    let size_bytes = u64::try_from(target.len()).unwrap_or(u64::MAX);
    Ok(CaTreeEntry {
        path: rel_path.to_string(),
        kind: CaTreeEntryKind::Symlink,
        blob_blake3: None,
        symlink_target: Some(target),
        size_bytes,
    })
}

fn read_file_entry(
    rel_path: &str,
    full_path: &Path,
    meta: &fs::Metadata,
) -> CaTreeResult<(CaTreeEntry, (String, Vec<u8>))> {
    let meta_size = meta.len();
    if meta_size > MAX_CA_TREE_FILE_BYTES {
        return Err(CaTreeError::FileTooLarge {
            path: rel_path.to_string(),
            size_bytes: meta_size,
            max_bytes: MAX_CA_TREE_FILE_BYTES,
        });
    }
    let raw_bytes =
        fs::read(full_path).map_err(|err| CaTreeError::Io(format!("reading file '{}': {err}", full_path.display())))?;
    let size_bytes = u64::try_from(raw_bytes.len()).unwrap_or(u64::MAX);
    if size_bytes > MAX_CA_TREE_FILE_BYTES {
        return Err(CaTreeError::FileTooLarge {
            path: rel_path.to_string(),
            size_bytes,
            max_bytes: MAX_CA_TREE_FILE_BYTES,
        });
    }
    let kind = if is_executable_file(meta) {
        CaTreeEntryKind::Executable
    } else {
        CaTreeEntryKind::File
    };
    let (blob_blake3, cas_bytes) = encode_blob_object(&raw_bytes);
    let entry = CaTreeEntry {
        path: rel_path.to_string(),
        kind,
        blob_blake3: Some(blob_blake3.clone()),
        symlink_target: None,
        size_bytes,
    };
    Ok((entry, (blob_blake3, cas_bytes)))
}

#[cfg(unix)]
fn is_executable_file(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    (meta.permissions().mode() & POSIX_EXEC_MASK) != 0
}

#[cfg(not(unix))]
fn is_executable_file(_meta: &fs::Metadata) -> bool {
    false
}

/// Fail-closed, BLAKE3-verified atomic materialization of a [`CaTreeManifest`] into `dest`.
///
/// Validates `manifest` against `expected_root` before touching disk, verifies every fetched
/// blob's domain-separated BLAKE3 digest and byte length, writes into a same-filesystem
/// staging directory, and atomically commits into `dest`.
pub fn materialize_tree_verified(
    manifest: &CaTreeManifest,
    expected_root: &str,
    fetch_blob: impl Fn(&str) -> CaTreeResult<Vec<u8>>,
    dest: &Path,
) -> CaTreeResult<MaterializeStats> {
    let validated_root = validate_manifest(manifest, expected_root)?;

    let parent_dir = resolve_stage_parent(dest)?;
    fs::create_dir_all(&parent_dir)
        .map_err(|err| CaTreeError::Io(format!("creating parent dir '{}': {err}", parent_dir.display())))?;

    let stage_dir = tempfile::Builder::new()
        .prefix(".ca-tree-stage-")
        .tempdir_in(&parent_dir)
        .map_err(|err| CaTreeError::Io(format!("creating staging dir in '{}': {err}", parent_dir.display())))?;

    let mut verified_blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut files_written: usize = 0;
    let mut symlinks_created: usize = 0;

    for entry in &manifest.entries {
        validate_ca_tree_path(&entry.path)?;
        let staged_path = stage_dir.path().join(&entry.path);
        if let Some(parent) = staged_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| CaTreeError::Io(format!("creating dir '{}': {err}", parent.display())))?;
        }
        match entry.kind {
            CaTreeEntryKind::File | CaTreeEntryKind::Executable => {
                let blob_hash = entry.blob_blake3.as_deref().ok_or_else(|| CaTreeError::ManifestInvariant {
                    reason: format!("file entry '{}' missing blob_blake3", entry.path),
                })?;
                let raw_bytes = fetch_verified_raw_blob(
                    &entry.path,
                    blob_hash,
                    entry.size_bytes,
                    &fetch_blob,
                    &mut verified_blobs,
                )?;
                let is_exec = entry.kind == CaTreeEntryKind::Executable;
                write_staged_file(&staged_path, raw_bytes, is_exec)?;
                files_written = files_written.saturating_add(1);
            }
            CaTreeEntryKind::Symlink => {
                let target = entry.symlink_target.as_deref().ok_or_else(|| CaTreeError::ManifestInvariant {
                    reason: format!("symlink entry '{}' missing symlink_target", entry.path),
                })?;
                validate_symlink_target_confined(&entry.path, target)?;
                create_staged_symlink(target, &staged_path)?;
                symlinks_created = symlinks_created.saturating_add(1);
            }
        }
    }

    commit_staged_tree(stage_dir, dest, &parent_dir)?;

    debug_assert_eq!(files_written.saturating_add(symlinks_created), manifest.entry_count);
    Ok(MaterializeStats {
        root_blake3: validated_root,
        entry_count: manifest.entry_count,
        files_written,
        symlinks_created,
        total_bytes: manifest.total_bytes,
    })
}

fn fetch_verified_raw_blob<'a>(
    path: &str,
    blob_hash: &str,
    expected_size_bytes: u64,
    fetch_blob: &impl Fn(&str) -> CaTreeResult<Vec<u8>>,
    cache: &'a mut BTreeMap<String, Vec<u8>>,
) -> CaTreeResult<&'a [u8]> {
    if !cache.contains_key(blob_hash) {
        let cas_bytes = fetch_blob(blob_hash)?;
        let raw_slice = decode_and_verify_blob_object(path, blob_hash, expected_size_bytes, &cas_bytes)?;
        cache.insert(blob_hash.to_string(), raw_slice.to_vec());
    }
    let cached = cache.get(blob_hash).ok_or_else(|| CaTreeError::FetchBlob {
        blob_blake3: blob_hash.to_string(),
        reason: "verified blob missing from local materialization cache".to_string(),
    })?;
    let cached_size = u64::try_from(cached.len()).unwrap_or(u64::MAX);
    if cached_size != expected_size_bytes {
        return Err(CaTreeError::BlobSizeMismatch {
            path: path.to_string(),
            expected: expected_size_bytes,
            actual: cached_size,
        });
    }
    Ok(cached.as_slice())
}

fn resolve_stage_parent(dest: &Path) -> CaTreeResult<PathBuf> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        return Ok(parent.to_path_buf());
    }
    std::env::current_dir().map_err(|err| CaTreeError::Io(format!("resolving current directory: {err}")))
}

fn write_staged_file(staged_path: &Path, raw_bytes: &[u8], is_executable: bool) -> CaTreeResult<()> {
    let mut file = File::create(staged_path)
        .map_err(|err| CaTreeError::Io(format!("creating staged file '{}': {err}", staged_path.display())))?;
    file.write_all(raw_bytes)
        .map_err(|err| CaTreeError::Io(format!("writing staged file '{}': {err}", staged_path.display())))?;
    set_staged_file_permissions(staged_path, is_executable)?;
    Ok(())
}

#[cfg(unix)]
fn set_staged_file_permissions(staged_path: &Path, is_executable: bool) -> CaTreeResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if is_executable {
        POSIX_FILE_MODE_EXECUTABLE
    } else {
        POSIX_FILE_MODE_REGULAR
    };
    fs::set_permissions(staged_path, fs::Permissions::from_mode(mode))
        .map_err(|err| CaTreeError::Io(format!("chmod '{}': {err}", staged_path.display())))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_staged_file_permissions(_staged_path: &Path, _is_executable: bool) -> CaTreeResult<()> {
    Ok(())
}

#[cfg(unix)]
fn create_staged_symlink(target: &str, staged_path: &Path) -> CaTreeResult<()> {
    std::os::unix::fs::symlink(target, staged_path)
        .map_err(|err| CaTreeError::Io(format!("creating symlink '{}' -> '{target}': {err}", staged_path.display())))
}

#[cfg(not(unix))]
fn create_staged_symlink(_target: &str, staged_path: &Path) -> CaTreeResult<()> {
    Err(CaTreeError::Io(format!(
        "symlink creation unsupported on this platform for '{}'",
        staged_path.display()
    )))
}

fn commit_staged_tree(stage_dir: tempfile::TempDir, dest: &Path, parent_dir: &Path) -> CaTreeResult<()> {
    let stage_path = stage_dir.keep();
    if !dest.exists() && fs::symlink_metadata(dest).is_err() {
        if let Err(err) = fs::rename(&stage_path, dest) {
            let _ = fs::remove_dir_all(&stage_path);
            return Err(CaTreeError::Io(format!(
                "atomic rename '{}' -> '{}': {err}",
                stage_path.display(),
                dest.display()
            )));
        }
        return Ok(());
    }

    let backup_holder = tempfile::Builder::new().prefix(".ca-tree-old-").tempdir_in(parent_dir).map_err(|err| {
        let _ = fs::remove_dir_all(&stage_path);
        CaTreeError::Io(format!("creating swap backup dir in '{}': {err}", parent_dir.display()))
    })?;
    let backup_path = backup_holder.path().join("replaced");

    if let Err(err) = fs::rename(dest, &backup_path) {
        let _ = fs::remove_dir_all(&stage_path);
        return Err(CaTreeError::Io(format!("moving existing destination '{}' aside: {err}", dest.display())));
    }
    if let Err(err) = fs::rename(&stage_path, dest) {
        let _ = fs::rename(&backup_path, dest);
        let _ = fs::remove_dir_all(&stage_path);
        return Err(CaTreeError::Io(format!("atomic swap '{}' -> '{}': {err}", stage_path.display(), dest.display())));
    }
    drop(backup_holder);
    Ok(())
}

/// Offline bit-for-bit verification that `dir` matches `manifest` and `expected_root`.
///
/// Fails closed with `Err` if `manifest` itself fails validation against `expected_root`.
/// Returns `Ok(false)` if `dir` does not exist, has missing/extra entries, mismatched
/// file contents/sizes/permissions, or mismatched symlink targets.
pub fn verify_directory_matches_tree(dir: &Path, manifest: &CaTreeManifest, expected_root: &str) -> CaTreeResult<bool> {
    let _validated_root = validate_manifest(manifest, expected_root)?;

    let Ok(root_meta) = fs::symlink_metadata(dir) else {
        return Ok(false);
    };
    if !root_meta.is_dir() {
        return Ok(false);
    }

    let Some(observed_entries) = collect_directory_entries_for_verify(dir)? else {
        return Ok(false);
    };

    if observed_entries.len() != manifest.entries.len() {
        return Ok(false);
    }

    let is_equal = observed_entries == manifest.entries;
    debug_assert!(!is_equal || observed_entries.len() == manifest.entry_count);
    Ok(is_equal)
}

fn collect_directory_entries_for_verify(root: &Path) -> CaTreeResult<Option<Vec<CaTreeEntry>>> {
    let mut entries: Vec<CaTreeEntry> = Vec::with_capacity(64);
    let mut dir_stack: Vec<(PathBuf, String, u32)> = Vec::with_capacity(16);
    dir_stack.push((root.to_path_buf(), String::new(), 0_u32));

    while let Some((current_dir, rel_prefix, depth)) = dir_stack.pop() {
        if depth > MAX_CA_TREE_WALK_DEPTH {
            return Ok(None);
        }
        let read_dir = fs::read_dir(&current_dir)
            .map_err(|err| CaTreeError::Io(format!("listing directory '{}': {err}", current_dir.display())))?;
        let mut children: Vec<(String, PathBuf)> = Vec::with_capacity(16);
        for item in read_dir {
            let dir_entry =
                item.map_err(|err| CaTreeError::Io(format!("reading entry in '{}': {err}", current_dir.display())))?;
            let Ok(file_name) = dir_entry.file_name().into_string() else {
                return Ok(None);
            };
            let rel_path = if rel_prefix.is_empty() {
                file_name
            } else {
                format!("{rel_prefix}/{file_name}")
            };
            if validate_ca_tree_path(&rel_path).is_err() {
                return Ok(None);
            }
            children.push((rel_path, dir_entry.path()));
        }
        children.sort_by(|left, right| left.0.cmp(&right.0));

        for (rel_path, full_path) in children {
            let meta = fs::symlink_metadata(&full_path)
                .map_err(|err| CaTreeError::Io(format!("stat '{}': {err}", full_path.display())))?;
            let file_type = meta.file_type();
            if file_type.is_dir() {
                dir_stack.push((full_path, rel_path, depth.saturating_add(1)));
                continue;
            }
            if entries.len() >= MAX_CA_TREE_ENTRIES {
                return Ok(None);
            }
            if file_type.is_symlink() {
                let Ok(entry) = read_symlink_entry(&rel_path, &full_path) else {
                    return Ok(None);
                };
                entries.push(entry);
            } else if file_type.is_file() {
                let Some(entry) = hash_file_entry_streaming(&rel_path, &full_path, &meta)? else {
                    return Ok(None);
                };
                entries.push(entry);
            } else {
                return Ok(None);
            }
        }
    }

    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(Some(entries))
}

fn hash_file_entry_streaming(
    rel_path: &str,
    full_path: &Path,
    meta: &fs::Metadata,
) -> CaTreeResult<Option<CaTreeEntry>> {
    if meta.len() > MAX_CA_TREE_FILE_BYTES {
        return Ok(None);
    }
    let mut file = File::open(full_path)
        .map_err(|err| CaTreeError::Io(format!("opening file '{}': {err}", full_path.display())))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(CA_TREE_BLOB_DOMAIN);
    let mut buf = vec![0_u8; STREAM_HASH_CHUNK_BYTES];
    let mut total_read: u64 = 0;

    loop {
        let read_n = file
            .read(&mut buf)
            .map_err(|err| CaTreeError::Io(format!("reading file '{}': {err}", full_path.display())))?;
        if read_n == 0 {
            break;
        }
        total_read = total_read.saturating_add(u64::try_from(read_n).unwrap_or(u64::MAX));
        if total_read > MAX_CA_TREE_FILE_BYTES {
            return Ok(None);
        }
        hasher.update(&buf[..read_n]);
    }

    let blob_blake3 = hasher.finalize().to_hex().to_string();
    let kind = if is_executable_file(meta) {
        CaTreeEntryKind::Executable
    } else {
        CaTreeEntryKind::File
    };
    Ok(Some(CaTreeEntry {
        path: rel_path.to_string(),
        kind,
        blob_blake3: Some(blob_blake3),
        symlink_target: None,
        size_bytes: total_read,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_hex() -> String {
        blake3::hash(b"sample-ca-tree-digest").to_hex().to_string()
    }

    #[test]
    fn parse_tree_ref_accepts_canonical_forms_and_rejects_invalid() {
        let hex = sample_hex();
        assert_eq!(parse_tree_ref(&hex).expect("raw hex"), hex);
        assert_eq!(parse_tree_ref(&format!("b3:{hex}")).expect("b3 prefix"), hex);
        assert_eq!(parse_tree_ref(&format!("tree://{hex}")).expect("tree uri"), hex);

        for invalid in [
            "",
            "abc",
            &hex.to_ascii_uppercase(),
            &format!("tree://{}", hex.to_ascii_uppercase()),
            &format!("b3:{hex}0"),
            &format!("http://{hex}"),
            &format!(" {hex}"),
            &format!("{hex}\n"),
        ] {
            let err = parse_tree_ref(invalid).expect_err("invalid tree ref must fail");
            assert!(matches!(err, CaTreeError::InvalidTreeRef { .. }));
        }
    }

    #[test]
    fn snapshot_is_deterministic_excludes_vcs_and_deduplicates_blobs() {
        let src_a = tempfile::tempdir().expect("tempdir a");
        let src_b = tempfile::tempdir().expect("tempdir b");

        for root in [src_a.path(), src_b.path()] {
            fs::create_dir_all(root.join("sub")).expect("sub dir");
            fs::create_dir_all(root.join(".git")).expect("git dir");
            fs::create_dir_all(root.join(".jj")).expect("jj dir");
            fs::create_dir_all(root.join("target")).expect("target dir");
            fs::create_dir_all(root.join(".direnv")).expect("direnv dir");

            fs::write(root.join("a.txt"), b"identical-content").expect("write a");
            fs::write(root.join("sub/b.txt"), b"identical-content").expect("write b");
            fs::write(root.join("sub/run.sh"), b"#!/bin/true\n").expect("write exec");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(root.join("sub/run.sh"), fs::Permissions::from_mode(0o755)).expect("chmod exec");
                std::os::unix::fs::symlink("../a.txt", root.join("sub/link.txt")).expect("symlink");
            }
            fs::write(root.join(".git/HEAD"), b"ref: refs/heads/main\n").expect("git head");
            fs::write(root.join(".jj/state"), b"jj").expect("jj state");
            fs::write(root.join("target/out.bin"), b"ignored").expect("target out");
            fs::write(root.join(".direnv/env"), b"ignored").expect("direnv env");
        }

        let (manifest_a, blobs_a) = snapshot_directory(src_a.path(), true).expect("snapshot a");
        let (manifest_b, blobs_b) = snapshot_directory(src_b.path(), true).expect("snapshot b");

        assert_eq!(manifest_a, manifest_b);
        assert_eq!(manifest_a.schema, CA_TREE_MANIFEST_SCHEMA);
        assert_eq!(blobs_a, blobs_b);
        // `a.txt` and `sub/b.txt` share a single blob, plus `sub/run.sh` = 2 unique blobs.
        assert_eq!(blobs_a.len(), 2);
        assert!(manifest_a.entries.iter().all(|e| !e.path.starts_with(".git")));
        assert!(manifest_a.entries.iter().all(|e| !e.path.starts_with(".jj")));
        assert!(manifest_a.entries.iter().all(|e| !e.path.starts_with("target")));
        assert!(manifest_a.entries.iter().all(|e| !e.path.starts_with(".direnv")));

        let (manifest_with_vcs, _) = snapshot_directory(src_a.path(), false).expect("snapshot with vcs");
        assert!(manifest_with_vcs.entry_count > manifest_a.entry_count);
    }

    #[test]
    fn materialize_and_verify_roundtrip_and_tamper_detection() {
        let src = tempfile::tempdir().expect("src");
        fs::create_dir_all(src.path().join("pkg")).expect("pkg dir");
        fs::write(src.path().join("hello.txt"), b"hello ca tree").expect("write hello");
        fs::write(src.path().join("pkg/tool"), b"exec-bytes").expect("write tool");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(src.path().join("pkg/tool"), fs::Permissions::from_mode(0o755)).expect("chmod tool");
            std::os::unix::fs::symlink("../hello.txt", src.path().join("pkg/ref.txt")).expect("symlink");
        }

        let (manifest, blobs) = snapshot_directory(src.path(), true).expect("snapshot");
        let (encoded_root, manifest_wire) = encode_manifest_object(&manifest).expect("encode manifest");
        assert_eq!(encoded_root, manifest.root_blake3);
        let decoded =
            decode_manifest_object(&format!("tree://{encoded_root}"), &manifest_wire).expect("decode manifest");
        assert_eq!(decoded, manifest);

        let blob_map: BTreeMap<String, Vec<u8>> = blobs.into_iter().collect();
        let dest_parent = tempfile::tempdir().expect("dest parent");
        let dest = dest_parent.path().join("materialized");

        let stats = materialize_tree_verified(
            &decoded,
            &format!("b3:{}", decoded.root_blake3),
            |digest| {
                blob_map.get(digest).cloned().ok_or_else(|| CaTreeError::FetchBlob {
                    blob_blake3: digest.to_string(),
                    reason: "not found".to_string(),
                })
            },
            &dest,
        )
        .expect("materialize");

        assert_eq!(stats.root_blake3, manifest.root_blake3);
        assert_eq!(stats.entry_count, manifest.entry_count);
        assert!(verify_directory_matches_tree(&dest, &manifest, &manifest.root_blake3).expect("verify ok"));

        // Mutating a file invalidates verification.
        fs::write(dest.join("hello.txt"), b"tampered content").expect("tamper file");
        assert!(
            !verify_directory_matches_tree(&dest, &manifest, &manifest.root_blake3).expect("verify detects tamper")
        );
    }

    #[test]
    fn tampered_blob_fails_closed_without_creating_dest() {
        let src = tempfile::tempdir().expect("src");
        fs::write(src.path().join("config.ncl"), b"{ x = 1 }").expect("write config");
        let (manifest, blobs) = snapshot_directory(src.path(), true).expect("snapshot");
        let mut blob_map: BTreeMap<String, Vec<u8>> = blobs.into_iter().collect();

        // Corrupt a single byte in the stored blob.
        let first_key = blob_map.keys().next().expect("blob key").clone();
        if let Some(bytes) = blob_map.get_mut(&first_key) {
            let last_idx = bytes.len().saturating_sub(1);
            bytes[last_idx] ^= 0xFF;
        }

        let dest_parent = tempfile::tempdir().expect("dest parent");
        let dest = dest_parent.path().join("should-not-exist");
        let err = materialize_tree_verified(
            &manifest,
            &manifest.root_blake3,
            |digest| {
                blob_map.get(digest).cloned().ok_or_else(|| CaTreeError::FetchBlob {
                    blob_blake3: digest.to_string(),
                    reason: "missing".to_string(),
                })
            },
            &dest,
        )
        .expect_err("tampered blob must fail closed");

        assert!(matches!(err, CaTreeError::BlobDigestMismatch { .. }));
        assert!(!dest.exists(), "failed materialization must not create dest");
    }

    #[test]
    fn path_traversal_and_symlink_escape_rejected_fail_closed() {
        let (blob_hash, blob_wire) = encode_blob_object(b"evil");
        let bad_entry = CaTreeEntry {
            path: "../escape".to_string(),
            kind: CaTreeEntryKind::File,
            blob_blake3: Some(blob_hash.clone()),
            symlink_target: None,
            size_bytes: 4,
        };
        let entries = vec![bad_entry];
        let raw_json = serde_json::to_vec(&entries).expect("json");
        let mut wire = Vec::from(CA_TREE_ROOT_DOMAIN);
        wire.extend_from_slice(&raw_json);
        let forged_root = blake3::hash(&wire).to_hex().to_string();

        let bad_manifest = CaTreeManifest {
            schema: CA_TREE_MANIFEST_SCHEMA.to_string(),
            root_blake3: forged_root.clone(),
            entry_count: 1,
            total_bytes: 4,
            entries,
        };

        let dest_parent = tempfile::tempdir().expect("dest parent");
        let dest = dest_parent.path().join("out");
        let err = materialize_tree_verified(&bad_manifest, &forged_root, |_| Ok(blob_wire.clone()), &dest)
            .expect_err("path traversal must fail closed");
        assert!(matches!(err, CaTreeError::PathTraversal { .. }));
        assert!(!dest.exists());

        // Decoding the forged wire manifest must also reject traversal fail-closed.
        let decode_err = decode_manifest_object(&forged_root, &wire).expect_err("decode rejects traversal");
        assert!(matches!(decode_err, CaTreeError::PathTraversal { .. }));

        // Symlink escape rejected fail-closed.
        let escape_err =
            validate_symlink_target_confined("sub/link", "../../etc/passwd").expect_err("symlink escape must fail");
        assert!(matches!(escape_err, CaTreeError::SymlinkEscape { .. }));

        let abs_escape_err =
            validate_symlink_target_confined("link", "/etc/passwd").expect_err("absolute symlink must fail");
        assert!(matches!(abs_escape_err, CaTreeError::SymlinkEscape { .. }));
    }

    #[test]
    fn cross_domain_manifest_as_blob_is_rejected() {
        let src = tempfile::tempdir().expect("src");
        fs::write(src.path().join("a.txt"), b"hello").expect("write a");
        let (manifest, _) = snapshot_directory(src.path(), true).expect("snapshot");
        let (root_hash, manifest_wire) = encode_manifest_object(&manifest).expect("encode manifest");

        // Even if an attacker puts manifest's digest as blob_blake3, domain check fails closed.
        let err = decode_and_verify_blob_object("a.txt", &root_hash, 5, &manifest_wire)
            .expect_err("manifest bytes must not decode as a file blob");
        assert!(matches!(err, CaTreeError::BlobDomainMismatch { .. }));
    }
}
