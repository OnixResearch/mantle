#![forbid(unsafe_code)]
//! Pure-Rust Cross-OS Canonical Tree Admission & Deterministic Digest Engine
//! (`mantle.canonical-tree.v1`).
//!
//! Normalizes filesystem trees into a strict, OS-agnostic canonical form and
//! mints a linear, non-forgeable [`VerifiedCanonicalTree`] witness proving that
//! a source tree is free of cross-OS filesystem hazards across Linux (`ext4`,
//! `tmpfs`), macOS (`APFS`, `HFS+`), and Windows (`NTFS`):
//! - Rejects case-insensitive file and nested-directory collisions on every OS.
//! - Rejects Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`,
//!   `LPT1`..`LPT9`, with or without extensions), trailing dots or spaces, and Windows-illegal
//!   characters (`<`, `>`, `:`, `"`, `|`, `?`, `*`, and control bytes).
//! - Rejects macOS NFD / decomposed Unicode combining mark sequences (such as `e\u{0301}` vs
//!   precomposed NFC `\u{00E9}`).
//! - Rejects path traversal (`..`, `.`, leading/trailing `/`, backslashes `\`, empty segments) and
//!   symlink escapes (absolute targets or `..` climbing above the tree root).
//! - Strips non-deterministic host metadata (`mtime`, `ctime`, `uid`, `gid`, `xattrs`), normalizes
//!   permissions to canonical `Executable(0755)`, `Regular(0644)`, or `Symlink`, optionally
//!   normalizes CRLF -> LF on text manifests, sorts entries in strict UTF-8 lexical order, and
//!   computes a domain-separated FIPS 180-4 SHA-256 digest (`mantle.canonical-tree.v1`).
//!
//! # Unforgeability Invariants (`VerifiedCanonicalTree`)
//!
//! 1. Direct struct-literal forgery is rejected (all fields are private):
//! ```compile_fail
//! use mantle_platform::canonical_tree::VerifiedCanonicalTree;
//! let _forged = VerifiedCanonicalTree {
//!     domain: "mantle.canonical-tree.v1",
//!     digest: [0u8; 32],
//!     digest_hex: "00".repeat(32),
//!     canonical_bytes: Vec::new(),
//!     entries: Vec::new(),
//!     crlf_normalized_files: 0,
//!     stripped_xattr_count: 0,
//!     _sealed: (),
//! };
//! ```
//!
//! 2. `Default` construction is rejected:
//! ```compile_fail
//! use mantle_platform::canonical_tree::VerifiedCanonicalTree;
//! let _forged = VerifiedCanonicalTree::default();
//! ```
//!
//! 3. Linear ownership: `Clone` is not implemented:
//! ```compile_fail
//! use mantle_platform::canonical_tree::VerifiedCanonicalTree;
//! fn require_clone<T: Clone>() {}
//! require_clone::<VerifiedCanonicalTree>();
//! ```
//!
//! 4. Linear ownership: `Copy` is not implemented:
//! ```compile_fail
//! use mantle_platform::canonical_tree::VerifiedCanonicalTree;
//! fn require_copy<T: Copy>() {}
//! require_copy::<VerifiedCanonicalTree>();
//! ```
//!
//! 5. Deserialization forgery is rejected (`serde::Deserialize` is not implemented):
//! ```compile_fail
//! use mantle_platform::canonical_tree::VerifiedCanonicalTree;
//! fn require_deserialize<'de, T: serde::Deserialize<'de>>() {}
//! require_deserialize::<VerifiedCanonicalTree>();
//! ```
//!
//! 6. No raw `pub fn new` constructor exists:
//! ```compile_fail
//! use mantle_platform::canonical_tree::VerifiedCanonicalTree;
//! let _forged = VerifiedCanonicalTree::new();
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

use serde::Serialize;

/// Domain separation string embedded in every canonical tree digest.
pub const CANONICAL_TREE_DOMAIN: &str = "mantle.canonical-tree.v1";

/// Maximum number of entries admitted in a single canonical tree.
pub const MAX_CANONICAL_TREE_ENTRIES: usize = 65_536;

/// Maximum UTF-8 byte length of a normalized relative path.
pub const MAX_CANONICAL_PATH_BYTES: usize = 4_096;

/// Maximum UTF-8 byte length of a single path segment (POSIX / APFS / NTFS limit).
pub const MAX_CANONICAL_SEGMENT_BYTES: usize = 255;

/// Maximum UTF-8 byte length of a symbolic link target.
pub const MAX_SYMLINK_TARGET_BYTES: usize = 4_096;

const KIND_TAG_REGULAR: u8 = 0x01;
const KIND_TAG_EXECUTABLE: u8 = 0x02;
const KIND_TAG_SYMLINK: u8 = 0x03;

const WINDOWS_RESERVED_DEVICES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

const WINDOWS_ILLEGAL_CHARS: &[char] = &['<', '>', ':', '"', '|', '?', '*'];

const TEXT_MANIFEST_EXTENSIONS: &[&str] = &["toml", "json", "ncl", "yaml", "yml", "txt", "md", "lock", "cfg", "ini"];

const TEXT_MANIFEST_FILENAMES: &[&str] = &[
    ".gitignore",
    ".gitattributes",
    "Cargo.toml",
    "Cargo.lock",
    "flake.nix",
    "Makefile",
];

/// Canonical permission classification after stripping host-specific mode bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
pub enum CanonicalMode {
    /// Non-executable regular file (canonical mode `0644`).
    Regular,
    /// Executable regular file (canonical mode `0755`).
    Executable,
    /// Relative symbolic link proven not to escape the tree root.
    Symlink,
}

impl CanonicalMode {
    /// Returns the canonical octal mode representation (`0o644`, `0o755`, or `0o120000`).
    #[must_use]
    pub const fn mode_octal(self) -> u32 {
        match self {
            Self::Regular => 0o644,
            Self::Executable => 0o755,
            Self::Symlink => 0o120_000,
        }
    }

    /// Normalizes raw host POSIX/Windows permission bits into canonical form.
    #[must_use]
    pub const fn from_raw_mode(raw_mode: u32, is_symlink: bool) -> Self {
        if is_symlink {
            Self::Symlink
        } else if (raw_mode & 0o111) != 0 {
            Self::Executable
        } else {
            Self::Regular
        }
    }

    const fn kind_tag(self) -> u8 {
        match self {
            Self::Regular => KIND_TAG_REGULAR,
            Self::Executable => KIND_TAG_EXECUTABLE,
            Self::Symlink => KIND_TAG_SYMLINK,
        }
    }
}

/// Host filesystem metadata attached to an unadmitted raw entry.
///
/// Every timestamp, owner ID, raw mode bit, and extended attribute is stripped
/// during canonicalization so tree digests remain invariant across OSes,
/// filesystems, users, and clocks.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RawTreeMetadata {
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub ctime_secs: i64,
    pub ctime_nanos: u32,
    pub uid: u32,
    pub gid: u32,
    pub raw_mode: u32,
    pub xattrs: Vec<(String, Vec<u8>)>,
}

/// Unadmitted entry payload prior to canonical tree verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RawEntryContent {
    File {
        bytes: Vec<u8>,
        executable: bool,
        normalize_crlf: bool,
    },
    Symlink {
        target: String,
    },
}

/// A single unadmitted filesystem entry supplied to [`admit_canonical_tree`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawTreeEntry {
    pub path: String,
    pub content: RawEntryContent,
    pub metadata: RawTreeMetadata,
}

/// Policy knobs controlling deterministic tree canonicalization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CanonicalTreeOptions {
    /// Normalize `\r\n` to `\n` for recognized UTF-8 text manifests in addition
    /// to entries that explicitly request `normalize_crlf: true`.
    pub normalize_text_manifest_crlf: bool,
}

impl CanonicalTreeOptions {
    /// Strict byte-exact mode (only entries with `normalize_crlf: true` convert CRLF).
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            normalize_text_manifest_crlf: false,
        }
    }

    /// Automatically normalizes CRLF -> LF on recognized text manifest files.
    #[must_use]
    pub const fn with_text_manifest_crlf_normalization() -> Self {
        Self {
            normalize_text_manifest_crlf: true,
        }
    }
}

/// A verified, normalized entry committed inside a [`VerifiedCanonicalTree`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CanonicalTreeEntry {
    pub path: String,
    pub mode: CanonicalMode,
    pub size_bytes: u64,
    pub content_sha256: [u8; 32],
    pub symlink_target: Option<String>,
}

/// Fail-closed admission error returned when a tree violates cross-OS determinism
/// or filesystem portability invariants.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CanonicalTreeError {
    EmptyTree,
    TooManyEntries {
        count: usize,
        max: usize,
    },
    EmptyPath,
    PathTooLong {
        path: String,
        bytes: usize,
        max: usize,
    },
    SegmentTooLong {
        path: String,
        segment: String,
        bytes: usize,
        max: usize,
    },
    InvalidUtf8Path {
        display: String,
    },
    BackslashSeparator {
        path: String,
    },
    LeadingOrTrailingSlash {
        path: String,
    },
    EmptySegment {
        path: String,
    },
    PathTraversal {
        path: String,
        segment: String,
    },
    ControlCharacter {
        path: String,
        codepoint: u32,
    },
    WindowsDrivePrefix {
        path: String,
    },
    WindowsIllegalChar {
        path: String,
        segment: String,
        ch: char,
    },
    WindowsReservedDeviceName {
        path: String,
        segment: String,
    },
    TrailingDotOrSpace {
        path: String,
        segment: String,
    },
    DecomposedUnicode {
        path: String,
        segment: String,
        codepoint: u32,
    },
    DuplicatePath {
        path: String,
    },
    CaseCollision {
        first: String,
        second: String,
        folded: String,
    },
    PathTypeConflict {
        path: String,
        existing: String,
    },
    SymlinkEscape {
        path: String,
        target: String,
        reason: &'static str,
    },
    InvalidSymlinkTarget {
        path: String,
        target: String,
        reason: &'static str,
    },
    UnsupportedFileType {
        path: String,
    },
    Io {
        path: String,
        message: String,
    },
}

impl fmt::Display for CanonicalTreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyTree => write!(f, "canonical tree must contain at least one entry"),
            Self::TooManyEntries { count, max } => {
                write!(f, "canonical tree has {count} entries (maximum {max})")
            }
            Self::EmptyPath => write!(f, "entry path must not be empty"),
            Self::PathTooLong { path, bytes, max } => {
                write!(f, "path {path:?} is {bytes} bytes (maximum {max})")
            }
            Self::SegmentTooLong {
                path,
                segment,
                bytes,
                max,
            } => write!(f, "segment {segment:?} in {path:?} is {bytes} bytes (maximum {max})"),
            Self::InvalidUtf8Path { display } => {
                write!(f, "filesystem path {display:?} is not valid UTF-8")
            }
            Self::BackslashSeparator { path } => {
                write!(f, "path {path:?} contains non-portable backslash separator")
            }
            Self::LeadingOrTrailingSlash { path } => {
                write!(f, "path {path:?} must not start or end with '/'")
            }
            Self::EmptySegment { path } => {
                write!(f, "path {path:?} contains an empty segment ('//')")
            }
            Self::PathTraversal { path, segment } => {
                write!(f, "path {path:?} contains forbidden traversal segment {segment:?}")
            }
            Self::ControlCharacter { path, codepoint } => {
                write!(f, "path {path:?} contains forbidden control character U+{codepoint:04X}")
            }
            Self::WindowsDrivePrefix { path } => {
                write!(f, "path {path:?} contains a Windows drive prefix")
            }
            Self::WindowsIllegalChar { path, segment, ch } => {
                write!(f, "segment {segment:?} in {path:?} contains Windows-illegal character {ch:?}")
            }
            Self::WindowsReservedDeviceName { path, segment } => {
                write!(f, "segment {segment:?} in {path:?} is a Windows reserved device name")
            }
            Self::TrailingDotOrSpace { path, segment } => {
                write!(f, "segment {segment:?} in {path:?} ends with a trailing dot or space")
            }
            Self::DecomposedUnicode {
                path,
                segment,
                codepoint,
            } => write!(
                f,
                "segment {segment:?} in {path:?} contains decomposed NFD/combining codepoint U+{codepoint:04X}"
            ),
            Self::DuplicatePath { path } => {
                write!(f, "duplicate canonical path {path:?}")
            }
            Self::CaseCollision { first, second, folded } => {
                write!(f, "cross-OS case-insensitive collision between {first:?} and {second:?} (folded {folded:?})")
            }
            Self::PathTypeConflict { path, existing } => {
                write!(f, "path {path:?} conflicts with existing file/directory prefix {existing:?}")
            }
            Self::SymlinkEscape { path, target, reason } => {
                write!(f, "symlink {path:?} -> {target:?} escapes canonical tree root: {reason}")
            }
            Self::InvalidSymlinkTarget { path, target, reason } => {
                write!(f, "invalid symlink {path:?} -> {target:?}: {reason}")
            }
            Self::UnsupportedFileType { path } => {
                write!(f, "unsupported special filesystem node at {path:?}")
            }
            Self::Io { path, message } => write!(f, "I/O error at {path:?}: {message}"),
        }
    }
}

impl std::error::Error for CanonicalTreeError {}

/// Linear, non-forgeable witness attesting that a filesystem tree passed every
/// cross-OS admission check and was hashed under [`CANONICAL_TREE_DOMAIN`].
///
/// This type intentionally omits `Clone`, `Copy`, `Default`, `Deserialize`,
/// public fields, and any `pub fn new` constructor; it can only be minted by
/// [`admit_canonical_tree`] or [`admit_directory_tree`].
#[derive(Debug, Eq, PartialEq)]
pub struct VerifiedCanonicalTree {
    domain: &'static str,
    digest: [u8; 32],
    digest_hex: String,
    canonical_bytes: Vec<u8>,
    entries: Vec<CanonicalTreeEntry>,
    crlf_normalized_files: usize,
    stripped_xattr_count: usize,
    _sealed: (),
}

impl VerifiedCanonicalTree {
    /// Returns the domain separation tag (`"mantle.canonical-tree.v1"`).
    #[must_use]
    pub const fn domain(&self) -> &'static str {
        self.domain
    }

    /// Returns the deterministic 32-byte FIPS 180-4 SHA-256 canonical tree digest.
    #[must_use]
    pub const fn digest(&self) -> &[u8; 32] {
        &self.digest
    }

    /// Returns the lowercase 64-character hex encoding of [`Self::digest`].
    #[must_use]
    pub fn digest_hex(&self) -> &str {
        &self.digest_hex
    }

    /// Returns the canonical length-prefixed serialization bytes hashed into [`Self::digest`].
    #[must_use]
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical_bytes
    }

    /// Returns all admitted entries in strict UTF-8 lexical path order.
    #[must_use]
    pub fn entries(&self) -> &[CanonicalTreeEntry] {
        &self.entries
    }

    /// Returns the total number of admitted entries.
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Returns how many files had `\r\n` sequences normalized to `\n`.
    #[must_use]
    pub const fn crlf_normalized_files(&self) -> usize {
        self.crlf_normalized_files
    }

    /// Returns how many host extended attributes were stripped during admission.
    #[must_use]
    pub const fn stripped_xattr_count(&self) -> usize {
        self.stripped_xattr_count
    }

    /// Consumes the linear witness and yields its 32-byte digest and canonical bytes.
    #[must_use]
    pub fn into_digest_and_bytes(self) -> ([u8; 32], Vec<u8>) {
        (self.digest, self.canonical_bytes)
    }
}

/// Validates a relative path against all Linux, macOS, and Windows portability
/// hazards and returns its individual segments on success.
pub fn validate_canonical_path(path: &str) -> Result<Vec<&str>, CanonicalTreeError> {
    if path.is_empty() {
        return Err(CanonicalTreeError::EmptyPath);
    }
    if path.len() > MAX_CANONICAL_PATH_BYTES {
        return Err(CanonicalTreeError::PathTooLong {
            path: path.to_string(),
            bytes: path.len(),
            max: MAX_CANONICAL_PATH_BYTES,
        });
    }
    if let Some(ch) = path.chars().find(|&c| u32::from(c) <= 0x1F || c == '\u{007F}') {
        return Err(CanonicalTreeError::ControlCharacter {
            path: path.to_string(),
            codepoint: u32::from(ch),
        });
    }
    if path.contains('\\') {
        return Err(CanonicalTreeError::BackslashSeparator { path: path.to_string() });
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(CanonicalTreeError::LeadingOrTrailingSlash { path: path.to_string() });
    }
    if has_windows_drive_prefix(path) {
        return Err(CanonicalTreeError::WindowsDrivePrefix { path: path.to_string() });
    }

    let mut segments = Vec::new();
    for segment in path.split('/') {
        if segment.is_empty() {
            return Err(CanonicalTreeError::EmptySegment { path: path.to_string() });
        }
        if segment == "." || segment == ".." {
            return Err(CanonicalTreeError::PathTraversal {
                path: path.to_string(),
                segment: segment.to_string(),
            });
        }
        validate_segment_hazards(path, segment)?;
        segments.push(segment);
    }

    Ok(segments)
}

/// Validates that a symbolic link at `link_path` pointing to `target` stays
/// strictly confined inside the tree root and avoids cross-OS path hazards.
pub fn validate_symlink_target(link_path: &str, target: &str) -> Result<String, CanonicalTreeError> {
    if target.is_empty() {
        return Err(CanonicalTreeError::InvalidSymlinkTarget {
            path: link_path.to_string(),
            target: target.to_string(),
            reason: "symlink target must not be empty",
        });
    }
    if target.len() > MAX_SYMLINK_TARGET_BYTES {
        return Err(CanonicalTreeError::InvalidSymlinkTarget {
            path: link_path.to_string(),
            target: target.to_string(),
            reason: "symlink target exceeds maximum byte length",
        });
    }
    if let Some(ch) = target.chars().find(|&c| u32::from(c) <= 0x1F || c == '\u{007F}') {
        return Err(CanonicalTreeError::ControlCharacter {
            path: link_path.to_string(),
            codepoint: u32::from(ch),
        });
    }
    if target.contains('\\') {
        return Err(CanonicalTreeError::SymlinkEscape {
            path: link_path.to_string(),
            target: target.to_string(),
            reason: "backslash separators are forbidden in portable symlink targets",
        });
    }
    if target.starts_with('/') {
        return Err(CanonicalTreeError::SymlinkEscape {
            path: link_path.to_string(),
            target: target.to_string(),
            reason: "absolute symlink targets are forbidden",
        });
    }
    if has_windows_drive_prefix(target) {
        return Err(CanonicalTreeError::SymlinkEscape {
            path: link_path.to_string(),
            target: target.to_string(),
            reason: "Windows drive-prefixed symlink targets are forbidden",
        });
    }
    if target.ends_with('/') {
        return Err(CanonicalTreeError::InvalidSymlinkTarget {
            path: link_path.to_string(),
            target: target.to_string(),
            reason: "symlink target must not end with '/'",
        });
    }

    let link_segments = validate_canonical_path(link_path)?;
    let mut stack: Vec<&str> = link_segments[..link_segments.len().saturating_sub(1)].to_vec();

    for segment in target.split('/') {
        if segment.is_empty() {
            return Err(CanonicalTreeError::InvalidSymlinkTarget {
                path: link_path.to_string(),
                target: target.to_string(),
                reason: "symlink target contains an empty segment ('//')",
            });
        }
        if segment == "." {
            continue;
        }
        if segment == ".." {
            if stack.pop().is_none() {
                return Err(CanonicalTreeError::SymlinkEscape {
                    path: link_path.to_string(),
                    target: target.to_string(),
                    reason: "relative '..' traversal climbs above canonical tree root",
                });
            }
            continue;
        }
        validate_segment_hazards(link_path, segment)?;
        stack.push(segment);
    }

    Ok(target.to_string())
}

/// Replaces `\r\n` sequences with `\n` and reports whether any bytes changed.
#[must_use]
pub fn normalize_crlf_to_lf(bytes: &[u8]) -> (Vec<u8>, bool) {
    let mut out = Vec::with_capacity(bytes.len());
    let mut changed = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            out.push(b'\n');
            changed = true;
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    (out, changed)
}

/// Validates, normalizes, sorts, and hashes an unadmitted tree into a linear,
/// non-forgeable [`VerifiedCanonicalTree`] witness.
pub fn admit_canonical_tree(
    raw_entries: &[RawTreeEntry],
    options: CanonicalTreeOptions,
) -> Result<VerifiedCanonicalTree, CanonicalTreeError> {
    if raw_entries.is_empty() {
        return Err(CanonicalTreeError::EmptyTree);
    }
    if raw_entries.len() > MAX_CANONICAL_TREE_ENTRIES {
        return Err(CanonicalTreeError::TooManyEntries {
            count: raw_entries.len(),
            max: MAX_CANONICAL_TREE_ENTRIES,
        });
    }

    // Sort indices by strict UTF-8 lexical path order first so both admission
    // checks and error reporting are 100% invariant to input / readdir order.
    let mut order: Vec<usize> = (0..raw_entries.len()).collect();
    order.sort_by(|&a, &b| raw_entries[a].path.as_bytes().cmp(raw_entries[b].path.as_bytes()));

    // Maps lowercase-folded path/prefix -> (exact_spelling, is_directory).
    let mut seen_folded: BTreeMap<String, (String, bool)> = BTreeMap::new();
    let mut canonical_entries = Vec::with_capacity(raw_entries.len());
    let mut crlf_normalized_files = 0usize;
    let mut stripped_xattr_count = 0usize;

    for &idx in &order {
        let raw = &raw_entries[idx];
        let segments = validate_canonical_path(&raw.path)?;

        // Register and verify every parent directory prefix for case-insensitive
        // collisions (e.g., `Src/a.rs` vs `src/b.rs`) and file-vs-dir conflicts.
        let mut prefix_exact = String::new();
        let mut prefix_folded = String::new();
        for seg in &segments[..segments.len().saturating_sub(1)] {
            if !prefix_exact.is_empty() {
                prefix_exact.push('/');
                prefix_folded.push('/');
            }
            prefix_exact.push_str(seg);
            prefix_folded.push_str(&seg.to_lowercase());

            if let Some((existing_exact, existing_is_dir)) = seen_folded.get(&prefix_folded) {
                if !existing_is_dir {
                    return Err(CanonicalTreeError::PathTypeConflict {
                        path: prefix_exact,
                        existing: existing_exact.clone(),
                    });
                }
                if existing_exact != &prefix_exact {
                    return Err(CanonicalTreeError::CaseCollision {
                        first: existing_exact.clone(),
                        second: prefix_exact,
                        folded: prefix_folded,
                    });
                }
            } else {
                seen_folded.insert(prefix_folded.clone(), (prefix_exact.clone(), true));
            }
        }

        // Register and verify the leaf entry path itself.
        let leaf_folded = raw.path.to_lowercase();
        if let Some((existing_exact, existing_is_dir)) = seen_folded.get(&leaf_folded) {
            if *existing_is_dir {
                return Err(CanonicalTreeError::PathTypeConflict {
                    path: raw.path.clone(),
                    existing: existing_exact.clone(),
                });
            }
            if existing_exact == &raw.path {
                return Err(CanonicalTreeError::DuplicatePath { path: raw.path.clone() });
            }
            return Err(CanonicalTreeError::CaseCollision {
                first: existing_exact.clone(),
                second: raw.path.clone(),
                folded: leaf_folded,
            });
        }
        seen_folded.insert(leaf_folded, (raw.path.clone(), false));

        stripped_xattr_count = stripped_xattr_count.saturating_add(raw.metadata.xattrs.len());

        let entry = match &raw.content {
            RawEntryContent::File {
                bytes,
                executable,
                normalize_crlf,
            } => {
                let should_normalize = *normalize_crlf
                    || (options.normalize_text_manifest_crlf
                        && is_text_manifest_path(&raw.path)
                        && !bytes.contains(&0));
                let normalized_storage;
                let effective_bytes: &[u8] = if should_normalize {
                    let (converted, changed) = normalize_crlf_to_lf(bytes);
                    if changed {
                        crlf_normalized_files += 1;
                    }
                    normalized_storage = converted;
                    &normalized_storage
                } else {
                    bytes.as_slice()
                };

                let mode = if *executable {
                    CanonicalMode::Executable
                } else {
                    CanonicalMode::Regular
                };
                let content_sha256 = sha256_bytes(effective_bytes);
                let size_bytes = u64::try_from(effective_bytes.len()).unwrap_or(u64::MAX);

                CanonicalTreeEntry {
                    path: raw.path.clone(),
                    mode,
                    size_bytes,
                    content_sha256,
                    symlink_target: None,
                }
            }
            RawEntryContent::Symlink { target } => {
                let verified_target = validate_symlink_target(&raw.path, target)?;
                let content_sha256 = sha256_bytes(verified_target.as_bytes());
                let size_bytes = u64::try_from(verified_target.len()).unwrap_or(u64::MAX);

                CanonicalTreeEntry {
                    path: raw.path.clone(),
                    mode: CanonicalMode::Symlink,
                    size_bytes,
                    content_sha256,
                    symlink_target: Some(verified_target),
                }
            }
        };

        canonical_entries.push(entry);
    }

    let canonical_bytes = serialize_canonical_entries(&canonical_entries);
    let digest = sha256_bytes(&canonical_bytes);
    let digest_hex = hex_encode_32(&digest);

    Ok(VerifiedCanonicalTree {
        domain: CANONICAL_TREE_DOMAIN,
        digest,
        digest_hex,
        canonical_bytes,
        entries: canonical_entries,
        crlf_normalized_files,
        stripped_xattr_count,
        _sealed: (),
    })
}

/// Walks a live directory tree on disk using 100% OS-agnostic `std::fs` calls
/// and admits it through [`admit_canonical_tree`].
///
/// Executable classification is inferred portably from binary/shebang magic
/// headers (`#!`, ELF, Mach-O, PE) rather than OS-specific permission APIs so
/// Linux, macOS, and Windows checkouts produce identical canonical digests.
pub fn admit_directory_tree(
    root: &Path,
    options: CanonicalTreeOptions,
) -> Result<VerifiedCanonicalTree, CanonicalTreeError> {
    let root_meta = fs::symlink_metadata(root).map_err(|err| CanonicalTreeError::Io {
        path: root.display().to_string(),
        message: err.to_string(),
    })?;
    if !root_meta.is_dir() {
        return Err(CanonicalTreeError::Io {
            path: root.display().to_string(),
            message: "root path is not a directory".to_string(),
        });
    }

    let mut raw_entries = Vec::new();
    collect_directory_entries(root, "", &mut raw_entries)?;
    admit_canonical_tree(&raw_entries, options)
}

fn collect_directory_entries(
    dir: &Path,
    rel_prefix: &str,
    out: &mut Vec<RawTreeEntry>,
) -> Result<(), CanonicalTreeError> {
    let read_dir = fs::read_dir(dir).map_err(|err| CanonicalTreeError::Io {
        path: dir.display().to_string(),
        message: err.to_string(),
    })?;

    for item in read_dir {
        let entry = item.map_err(|err| CanonicalTreeError::Io {
            path: dir.display().to_string(),
            message: err.to_string(),
        })?;
        let file_name_os = entry.file_name();
        let Some(file_name) = file_name_os.to_str() else {
            return Err(CanonicalTreeError::InvalidUtf8Path {
                display: entry.path().display().to_string(),
            });
        };

        let rel_path = if rel_prefix.is_empty() {
            file_name.to_string()
        } else {
            format!("{rel_prefix}/{file_name}")
        };

        let full_path = entry.path();
        let meta = fs::symlink_metadata(&full_path).map_err(|err| CanonicalTreeError::Io {
            path: full_path.display().to_string(),
            message: err.to_string(),
        })?;
        let file_type = meta.file_type();

        if file_type.is_symlink() {
            let target_path = fs::read_link(&full_path).map_err(|err| CanonicalTreeError::Io {
                path: full_path.display().to_string(),
                message: err.to_string(),
            })?;
            let Some(target) = target_path.to_str() else {
                return Err(CanonicalTreeError::InvalidUtf8Path {
                    display: target_path.display().to_string(),
                });
            };
            out.push(RawTreeEntry {
                path: rel_path,
                content: RawEntryContent::Symlink {
                    target: target.to_string(),
                },
                metadata: RawTreeMetadata::default(),
            });
        } else if file_type.is_dir() {
            // Validate directory name early so empty or nested hazardous dirs are caught.
            let _ = validate_canonical_path(&rel_path)?;
            collect_directory_entries(&full_path, &rel_path, out)?;
        } else if file_type.is_file() {
            let bytes = fs::read(&full_path).map_err(|err| CanonicalTreeError::Io {
                path: full_path.display().to_string(),
                message: err.to_string(),
            })?;
            let executable = has_portable_executable_magic(&bytes);
            out.push(RawTreeEntry {
                path: rel_path,
                content: RawEntryContent::File {
                    bytes,
                    executable,
                    normalize_crlf: false,
                },
                metadata: RawTreeMetadata::default(),
            });
        } else {
            return Err(CanonicalTreeError::UnsupportedFileType { path: rel_path });
        }
    }

    Ok(())
}

fn has_portable_executable_magic(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"#!") || bytes.starts_with(b"\x7FELF") {
        return true;
    }
    if bytes.len() >= 4 {
        let head = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if matches!(
            head,
            [0xFE, 0xED, 0xFA, 0xCF] | [0xCF, 0xFA, 0xED, 0xFE] | [0xCA, 0xFE, 0xBA, 0xBE] | [0xBE, 0xBA, 0xFE, 0xCA]
        ) {
            return true;
        }
    }
    bytes.len() >= 2 && bytes[0] == b'M' && bytes[1] == b'Z'
}

fn validate_segment_hazards(path: &str, segment: &str) -> Result<(), CanonicalTreeError> {
    if segment.len() > MAX_CANONICAL_SEGMENT_BYTES {
        return Err(CanonicalTreeError::SegmentTooLong {
            path: path.to_string(),
            segment: segment.to_string(),
            bytes: segment.len(),
            max: MAX_CANONICAL_SEGMENT_BYTES,
        });
    }
    if let Some(ch) = segment.chars().find(|c| WINDOWS_ILLEGAL_CHARS.contains(c)) {
        return Err(CanonicalTreeError::WindowsIllegalChar {
            path: path.to_string(),
            segment: segment.to_string(),
            ch,
        });
    }
    if is_windows_reserved_device_name(segment) {
        return Err(CanonicalTreeError::WindowsReservedDeviceName {
            path: path.to_string(),
            segment: segment.to_string(),
        });
    }
    if segment.ends_with('.') || segment.ends_with(' ') {
        return Err(CanonicalTreeError::TrailingDotOrSpace {
            path: path.to_string(),
            segment: segment.to_string(),
        });
    }
    if let Some(ch) = segment.chars().find(|&c| is_nfd_combining_or_decomposed_char(c)) {
        return Err(CanonicalTreeError::DecomposedUnicode {
            path: path.to_string(),
            segment: segment.to_string(),
            codepoint: u32::from(ch),
        });
    }
    Ok(())
}

fn has_windows_drive_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_windows_reserved_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    WINDOWS_RESERVED_DEVICES.contains(&upper.as_str())
}

fn is_nfd_combining_or_decomposed_char(ch: char) -> bool {
    let cp = u32::from(ch);
    matches!(
        cp,
        0x0300..=0x036F
            | 0x1100..=0x11FF
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0x3099..=0x309A
            | 0xFE20..=0xFE2F
    )
}

fn is_text_manifest_path(path: &str) -> bool {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    if TEXT_MANIFEST_FILENAMES.contains(&file_name) {
        return true;
    }
    if let Some((_, ext)) = file_name.rsplit_once('.') {
        let lower = ext.to_ascii_lowercase();
        return TEXT_MANIFEST_EXTENSIONS.contains(&lower.as_str());
    }
    false
}

fn serialize_canonical_entries(entries: &[CanonicalTreeEntry]) -> Vec<u8> {
    let domain_bytes = CANONICAL_TREE_DOMAIN.as_bytes();
    let mut buf = Vec::with_capacity(64 + entries.len() * 64);

    let domain_len = u32::try_from(domain_bytes.len()).unwrap_or(u32::MAX);
    buf.extend_from_slice(&domain_len.to_be_bytes());
    buf.extend_from_slice(domain_bytes);

    let entry_count = u64::try_from(entries.len()).unwrap_or(u64::MAX);
    buf.extend_from_slice(&entry_count.to_be_bytes());

    for entry in entries {
        let path_bytes = entry.path.as_bytes();
        let path_len = u32::try_from(path_bytes.len()).unwrap_or(u32::MAX);
        buf.extend_from_slice(&path_len.to_be_bytes());
        buf.extend_from_slice(path_bytes);
        buf.push(entry.mode.kind_tag());

        match &entry.symlink_target {
            Some(target) => {
                let target_bytes = target.as_bytes();
                let target_len = u32::try_from(target_bytes.len()).unwrap_or(u32::MAX);
                buf.extend_from_slice(&target_len.to_be_bytes());
                buf.extend_from_slice(target_bytes);
            }
            None => {
                buf.extend_from_slice(&entry.size_bytes.to_be_bytes());
                buf.extend_from_slice(&entry.content_sha256);
            }
        }
    }

    buf
}

/// Encodes a 32-byte digest into lowercase 64-character hexadecimal.
#[must_use]
pub fn hex_encode_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

// ============================================================================
// Pure-Rust FIPS 180-4 SHA-256 (zero external crates, zero unsafe)
// ============================================================================

const SHA256_INIT_STATE: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

struct Sha256Hasher {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_len_bytes: u64,
}

impl Sha256Hasher {
    const fn init() -> Self {
        Self {
            state: SHA256_INIT_STATE,
            block: [0u8; 64],
            block_len: 0,
            total_len_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len_bytes = self.total_len_bytes.wrapping_add(data.len() as u64);

        if self.block_len > 0 {
            let needed = 64 - self.block_len;
            if data.len() < needed {
                self.block[self.block_len..self.block_len + data.len()].copy_from_slice(data);
                self.block_len += data.len();
                return;
            }
            self.block[self.block_len..64].copy_from_slice(&data[..needed]);
            let chunk = self.block;
            compress_sha256_block(&mut self.state, &chunk);
            self.block_len = 0;
            data = &data[needed..];
        }

        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            let mut block = [0u8; 64];
            block.copy_from_slice(chunk);
            compress_sha256_block(&mut self.state, &block);
        }

        let remainder = chunks.remainder();
        if !remainder.is_empty() {
            self.block[..remainder.len()].copy_from_slice(remainder);
            self.block_len = remainder.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_len_bytes.wrapping_mul(8);

        self.block[self.block_len] = 0x80;
        self.block_len += 1;

        if self.block_len > 56 {
            for b in &mut self.block[self.block_len..64] {
                *b = 0;
            }
            let chunk = self.block;
            compress_sha256_block(&mut self.state, &chunk);
            self.block = [0u8; 64];
            self.block_len = 0;
        }

        for b in &mut self.block[self.block_len..56] {
            *b = 0;
        }
        self.block[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let final_chunk = self.block;
        compress_sha256_block(&mut self.state, &final_chunk);

        let mut digest = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }
}

fn compress_sha256_block(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, slot) in w.iter_mut().enumerate().take(16) {
        let base = i * 4;
        *slot = u32::from_be_bytes([block[base], block[base + 1], block[base + 2], block[base + 3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;

    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes the pure-Rust FIPS 180-4 SHA-256 digest of `data`.
#[must_use]
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256Hasher::init();
    hasher.update(data);
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_entry(path: &str, bytes: &[u8], executable: bool) -> RawTreeEntry {
        RawTreeEntry {
            path: path.to_string(),
            content: RawEntryContent::File {
                bytes: bytes.to_vec(),
                executable,
                normalize_crlf: false,
            },
            metadata: RawTreeMetadata::default(),
        }
    }

    #[test]
    fn fips_180_4_sha256_known_answer_vectors() {
        assert_eq!(
            hex_encode_32(&sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_encode_32(&sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_encode_32(&sha256_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let one_million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            hex_encode_32(&sha256_bytes(&one_million_a)),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn rejects_all_cross_os_hazards_fail_closed() {
        // Case collisions (direct and nested directories)
        assert!(matches!(
            admit_canonical_tree(
                &[
                    file_entry("src/Foo.rs", b"a", false),
                    file_entry("src/foo.rs", b"b", false),
                ],
                CanonicalTreeOptions::strict(),
            ),
            Err(CanonicalTreeError::CaseCollision { .. })
        ));
        assert!(matches!(
            admit_canonical_tree(
                &[file_entry("Src/a.rs", b"a", false), file_entry("src/b.rs", b"b", false),],
                CanonicalTreeOptions::strict(),
            ),
            Err(CanonicalTreeError::CaseCollision { .. })
        ));

        // Windows reserved device names
        for bad in [
            "CON",
            "con.txt",
            "dir/NUL.tar.gz",
            "dir/PRN",
            "dir/AUX.rs",
            "dir/COM1.bin",
            "dir/com9",
            "dir/LPT1.log",
            "dir/lpt9.txt",
        ] {
            assert!(
                matches!(
                    admit_canonical_tree(&[file_entry(bad, b"x", false)], CanonicalTreeOptions::strict()),
                    Err(CanonicalTreeError::WindowsReservedDeviceName { .. })
                ),
                "expected WindowsReservedDeviceName for {bad:?}"
            );
        }

        // Trailing dots / spaces
        for bad in ["foo.", "dir /bar.rs", "file.txt ", "a/b./c.rs"] {
            assert!(
                matches!(
                    admit_canonical_tree(&[file_entry(bad, b"x", false)], CanonicalTreeOptions::strict()),
                    Err(CanonicalTreeError::TrailingDotOrSpace { .. })
                ),
                "expected TrailingDotOrSpace for {bad:?}"
            );
        }

        // Windows-illegal characters
        for bad in [
            "foo:bar.rs",
            "a<b.rs",
            "a>b.rs",
            "a\"b.rs",
            "a|b.rs",
            "a?b.rs",
            "a*b.rs",
        ] {
            assert!(
                matches!(
                    admit_canonical_tree(&[file_entry(bad, b"x", false)], CanonicalTreeOptions::strict()),
                    Err(CanonicalTreeError::WindowsIllegalChar { .. })
                ),
                "expected WindowsIllegalChar for {bad:?}"
            );
        }
        assert!(matches!(
            admit_canonical_tree(&[file_entry("C:relative.rs", b"x", false)], CanonicalTreeOptions::strict()),
            Err(CanonicalTreeError::WindowsDrivePrefix { .. })
        ));

        // macOS NFD decomposed combining marks rejected, NFC precomposed accepted
        assert!(matches!(
            admit_canonical_tree(&[file_entry("docs/cafe\u{0301}.md", b"hi", false)], CanonicalTreeOptions::strict(),),
            Err(CanonicalTreeError::DecomposedUnicode { .. })
        ));
        assert!(
            admit_canonical_tree(&[file_entry("docs/caf\u{00E9}.md", b"hi", false)], CanonicalTreeOptions::strict(),)
                .is_ok()
        );

        // Path traversal & separators
        for bad in [
            "../secret.rs",
            "src/../secret.rs",
            "./src/lib.rs",
            "/etc/passwd",
            "src\\lib.rs",
            "src//lib.rs",
        ] {
            assert!(
                admit_canonical_tree(&[file_entry(bad, b"x", false)], CanonicalTreeOptions::strict(),).is_err(),
                "expected rejection for {bad:?}"
            );
        }

        // Symlink escapes rejected, internal relative symlinks accepted
        let escaping_abs = RawTreeEntry {
            path: "bin/tool".to_string(),
            content: RawEntryContent::Symlink {
                target: "/usr/bin/env".to_string(),
            },
            metadata: RawTreeMetadata::default(),
        };
        assert!(matches!(
            admit_canonical_tree(&[escaping_abs], CanonicalTreeOptions::strict()),
            Err(CanonicalTreeError::SymlinkEscape { .. })
        ));

        let escaping_rel = RawTreeEntry {
            path: "src/link".to_string(),
            content: RawEntryContent::Symlink {
                target: "../../outside".to_string(),
            },
            metadata: RawTreeMetadata::default(),
        };
        assert!(matches!(
            admit_canonical_tree(&[escaping_rel], CanonicalTreeOptions::strict()),
            Err(CanonicalTreeError::SymlinkEscape { .. })
        ));

        let internal_rel = RawTreeEntry {
            path: "src/bin/link".to_string(),
            content: RawEntryContent::Symlink {
                target: "../lib.rs".to_string(),
            },
            metadata: RawTreeMetadata::default(),
        };
        assert!(admit_canonical_tree(&[internal_rel], CanonicalTreeOptions::strict()).is_ok());
    }

    #[test]
    fn normalizes_crlf_manifests_and_strips_metadata() {
        let linux = vec![RawTreeEntry {
            path: "Cargo.toml".to_string(),
            content: RawEntryContent::File {
                bytes: b"[package]\nname = \"demo\"\n".to_vec(),
                executable: false,
                normalize_crlf: false,
            },
            metadata: RawTreeMetadata {
                mtime_secs: 1_700_000_000,
                mtime_nanos: 123,
                ctime_secs: 1_700_000_001,
                ctime_nanos: 456,
                uid: 1000,
                gid: 1000,
                raw_mode: 0o100_644,
                xattrs: vec![("user.linux".to_string(), vec![1, 2, 3])],
            },
        }];

        let windows = vec![RawTreeEntry {
            path: "Cargo.toml".to_string(),
            content: RawEntryContent::File {
                bytes: b"[package]\r\nname = \"demo\"\r\n".to_vec(),
                executable: false,
                normalize_crlf: false,
            },
            metadata: RawTreeMetadata {
                mtime_secs: 2_050_000_000,
                mtime_nanos: 999_999_999,
                ctime_secs: 1_600_000_000,
                ctime_nanos: 0,
                uid: 0,
                gid: 0,
                raw_mode: 0o100_666,
                xattrs: vec![
                    ("com.apple.quarantine".to_string(), b"0081;demo".to_vec()),
                    ("security.selinux".to_string(), b"unconfined".to_vec()),
                ],
            },
        }];

        let opts = CanonicalTreeOptions::with_text_manifest_crlf_normalization();
        let w_linux = admit_canonical_tree(&linux, opts).unwrap();
        let w_windows = admit_canonical_tree(&windows, opts).unwrap();

        assert_eq!(w_linux.domain(), CANONICAL_TREE_DOMAIN);
        assert_eq!(w_linux.digest(), w_windows.digest());
        assert_eq!(w_linux.digest_hex(), w_windows.digest_hex());
        assert_eq!(w_linux.canonical_bytes(), w_windows.canonical_bytes());
        assert_eq!(w_linux.crlf_normalized_files(), 0);
        assert_eq!(w_windows.crlf_normalized_files(), 1);
        assert_eq!(w_linux.stripped_xattr_count(), 1);
        assert_eq!(w_windows.stripped_xattr_count(), 2);
    }
}
