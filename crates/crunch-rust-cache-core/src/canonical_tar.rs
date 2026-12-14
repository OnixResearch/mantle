#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` deterministic POSIX USTAR `.tar` archive
//! canonicalizer and builder for Mantle source and closure bundles.
//!
//! Source and closure tarballs frequently leak non-deterministic host metadata
//! (`mtime`, `uid`, `gid`, `uname`, `gname`, `devmajor`, `devminor`,
//! non-canonical file permissions) and `readdir`-dependent entry ordering across
//! ZFS/ext4/tmpfs/APFS even when every file's content is identical.
//!
//! This module performs zero filesystem, environment, clock, process, or
//! network I/O. It strictly validates 512-byte POSIX USTAR tar blocks using
//! checked arithmetic and bounded iteration, fails closed on malformed headers,
//! non-USTAR/PAX/GNU extensions, traversal paths, NUL bytes, duplicate paths,
//! truncated payloads, or over-bound entry counts, normalizes every header
//! deterministically, sorts entries in strict lexicographical UTF-8 byte order,
//! and emits canonical two-block zero-terminated USTAR output.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

/// Schema identifier for canonical JSON POSIX USTAR tar canonicalization reports.
pub const TAR_CANONICALIZE_REPORT_SCHEMA: &str = "mantle.rust-cache.tar-canonicalize.v1";

/// Fixed byte width of every POSIX USTAR tar header and data block.
pub const USTAR_BLOCK_BYTES: usize = 512;

/// Canonical end-of-archive marker: two consecutive 512-byte zero blocks.
pub const USTAR_EOF_BYTES: usize = USTAR_BLOCK_BYTES * 2;

/// Maximum USTAR archive entries accepted by the canonicalizer and builder.
pub const MAX_USTAR_ENTRIES: usize = 16_384;

/// Maximum file payload size representable in an 11-digit octal USTAR `size`
/// field (8 GiB - 1 byte).
pub const MAX_USTAR_FILE_SIZE: u64 = 0o77_777_777_777;

const USTAR_MAGIC_NUL: &[u8; 6] = b"ustar\0";
const USTAR_MAGIC_SPACE: &[u8; 6] = b"ustar ";
const USTAR_VERSION_ZERO: &[u8; 2] = b"00";
const USTAR_VERSION_NUL: &[u8; 2] = b"\0\0";
const USTAR_VERSION_SPACE: &[u8; 2] = b" \0";
const USTAR_NAME_MAX_BYTES: usize = 100;
const USTAR_LINKNAME_MAX_BYTES: usize = 100;
const USTAR_PREFIX_MAX_BYTES: usize = 155;

const CANONICAL_MTIME: &[u8; 12] = b"00000000000\0";
const CANONICAL_ZERO_OCTAL_8: &[u8; 8] = b"0000000\0";
const CANONICAL_MODE_FILE_REGULAR: &[u8; 8] = b"0000644\0";
const CANONICAL_MODE_FILE_EXEC: &[u8; 8] = b"0000755\0";
const CANONICAL_MODE_DIRECTORY: &[u8; 8] = b"0000755\0";
const CANONICAL_MODE_SYMLINK: &[u8; 8] = b"0000777\0";

/// Canonical JSON report emitted by [`canonicalize_ustar_tar`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TarCanonicalizeReport {
    pub schema: String,
    pub input_blake3: String,
    pub output_blake3: String,
    pub changed: bool,
    pub entry_count: usize,
    pub headers_normalized: usize,
    pub entries_reordered: bool,
}

/// Kind of entry supported in a deterministic POSIX USTAR tar bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalTarEntryKind {
    /// Regular file with exact payload bytes and executable bit (`true` ->
    /// `0o0755`, `false` -> `0o0644`).
    File { data: Vec<u8>, executable: bool },
    /// Directory entry (canonical mode `0o0755`, path normalized with trailing
    /// `/`).
    Directory,
    /// Symbolic link entry (canonical mode `0o0777`, non-empty UTF-8 target up
    /// to 100 bytes).
    Symlink { target: String },
}

/// Pure input entry for [`build_canonical_ustar_tar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalTarEntry {
    pub path: String,
    pub kind: CanonicalTarEntryKind,
}

impl CanonicalTarEntry {
    /// Construct a regular file entry.
    #[must_use]
    pub fn file(path: impl Into<String>, data: impl Into<Vec<u8>>, executable: bool) -> Self {
        Self {
            path: path.into(),
            kind: CanonicalTarEntryKind::File {
                data: data.into(),
                executable,
            },
        }
    }

    /// Construct a directory entry.
    #[must_use]
    pub fn directory(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: CanonicalTarEntryKind::Directory,
        }
    }

    /// Construct a symbolic link entry.
    #[must_use]
    pub fn symlink(path: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: CanonicalTarEntryKind::Symlink { target: target.into() },
        }
    }
}

/// Fail-closed validation, canonicalization, or build error for POSIX USTAR
/// tar archives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TarCanonicalizeError {
    InvalidArchiveLength {
        byte_len: usize,
    },
    MissingEofBlocks,
    TrailingGarbageAfterEof {
        offset: usize,
    },
    TooManyEntries {
        max: usize,
    },
    InvalidHeaderMagic {
        entry_index: usize,
        offset: usize,
    },
    InvalidHeaderChecksum {
        entry_index: usize,
        offset: usize,
    },
    InvalidOctalField {
        entry_index: usize,
        field: &'static str,
    },
    UnsupportedTypeFlag {
        entry_index: usize,
        typeflag: u8,
    },
    InvalidEntryPath {
        entry_index: usize,
    },
    PathTooLongForUstar {
        entry_index: usize,
    },
    InvalidLinkTarget {
        entry_index: usize,
    },
    NonZeroPayloadForSpecialEntry {
        entry_index: usize,
        size: usize,
    },
    DuplicateEntryPath {
        entry_index: usize,
        path: String,
    },
    TruncatedPayload {
        entry_index: usize,
        declared_size: usize,
        remaining_bytes: usize,
    },
    NonZeroPadding {
        entry_index: usize,
        offset: usize,
    },
    FileTooLargeForUstar {
        entry_index: usize,
        size: usize,
    },
}

impl TarCanonicalizeError {
    /// Stable machine-readable error code for receipts and CLI diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidArchiveLength { .. } => "tar-canonicalize-invalid-archive-length",
            Self::MissingEofBlocks => "tar-canonicalize-missing-eof-blocks",
            Self::TrailingGarbageAfterEof { .. } => "tar-canonicalize-trailing-garbage-after-eof",
            Self::TooManyEntries { .. } => "tar-canonicalize-too-many-entries",
            Self::InvalidHeaderMagic { .. } => "tar-canonicalize-invalid-header-magic",
            Self::InvalidHeaderChecksum { .. } => "tar-canonicalize-invalid-header-checksum",
            Self::InvalidOctalField { .. } => "tar-canonicalize-invalid-octal-field",
            Self::UnsupportedTypeFlag { .. } => "tar-canonicalize-unsupported-typeflag",
            Self::InvalidEntryPath { .. } => "tar-canonicalize-invalid-entry-path",
            Self::PathTooLongForUstar { .. } => "tar-canonicalize-path-too-long",
            Self::InvalidLinkTarget { .. } => "tar-canonicalize-invalid-link-target",
            Self::NonZeroPayloadForSpecialEntry { .. } => "tar-canonicalize-nonzero-special-payload",
            Self::DuplicateEntryPath { .. } => "tar-canonicalize-duplicate-entry-path",
            Self::TruncatedPayload { .. } => "tar-canonicalize-truncated-payload",
            Self::NonZeroPadding { .. } => "tar-canonicalize-nonzero-padding",
            Self::FileTooLargeForUstar { .. } => "tar-canonicalize-file-too-large",
        }
    }
}

impl fmt::Display for TarCanonicalizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArchiveLength { byte_len } => {
                write!(f, "tar-canonicalize-invalid-archive-length:bytes={byte_len}")
            }
            Self::MissingEofBlocks => {
                f.write_str("tar-canonicalize-missing-eof-blocks:expected at least two 512-byte zero blocks")
            }
            Self::TrailingGarbageAfterEof { offset } => {
                write!(f, "tar-canonicalize-trailing-garbage-after-eof:offset={offset}")
            }
            Self::TooManyEntries { max } => {
                write!(f, "tar-canonicalize-too-many-entries:exceeded maximum {max} entries")
            }
            Self::InvalidHeaderMagic { entry_index, offset } => {
                write!(f, "tar-canonicalize-invalid-header-magic:entry={entry_index}:offset={offset}")
            }
            Self::InvalidHeaderChecksum { entry_index, offset } => {
                write!(f, "tar-canonicalize-invalid-header-checksum:entry={entry_index}:offset={offset}")
            }
            Self::InvalidOctalField { entry_index, field } => {
                write!(f, "tar-canonicalize-invalid-octal-field:entry={entry_index}:field={field}")
            }
            Self::UnsupportedTypeFlag { entry_index, typeflag } => {
                write!(f, "tar-canonicalize-unsupported-typeflag:entry={entry_index}:typeflag=0x{typeflag:02x}")
            }
            Self::InvalidEntryPath { entry_index } => {
                write!(f, "tar-canonicalize-invalid-entry-path:entry={entry_index}")
            }
            Self::PathTooLongForUstar { entry_index } => {
                write!(f, "tar-canonicalize-path-too-long:entry={entry_index}")
            }
            Self::InvalidLinkTarget { entry_index } => {
                write!(f, "tar-canonicalize-invalid-link-target:entry={entry_index}")
            }
            Self::NonZeroPayloadForSpecialEntry { entry_index, size } => {
                write!(f, "tar-canonicalize-nonzero-special-payload:entry={entry_index}:size={size}")
            }
            Self::DuplicateEntryPath { entry_index, path } => {
                write!(f, "tar-canonicalize-duplicate-entry-path:entry={entry_index}:path={path}")
            }
            Self::TruncatedPayload {
                entry_index,
                declared_size,
                remaining_bytes,
            } => write!(
                f,
                "tar-canonicalize-truncated-payload:entry={entry_index}:declared={declared_size}:remaining={remaining_bytes}"
            ),
            Self::NonZeroPadding { entry_index, offset } => {
                write!(f, "tar-canonicalize-nonzero-padding:entry={entry_index}:offset={offset}")
            }
            Self::FileTooLargeForUstar { entry_index, size } => {
                write!(f, "tar-canonicalize-file-too-large:entry={entry_index}:size={size}")
            }
        }
    }
}

impl core::error::Error for TarCanonicalizeError {}

/// Returns `true` when `bytes` begins with a 512-byte header containing POSIX
/// USTAR (`"ustar\0"`) or GNU-style USTAR (`"ustar "`) magic at offset 257.
#[must_use]
pub fn has_ustar_tar_header(bytes: &[u8]) -> bool {
    if bytes.len() < USTAR_BLOCK_BYTES {
        return false;
    }
    let magic = &bytes[257..263];
    magic == USTAR_MAGIC_NUL || magic == USTAR_MAGIC_SPACE
}

struct ParsedTarEntry<'a> {
    original_index: usize,
    canonical_path: String,
    canonical_header: [u8; USTAR_BLOCK_BYTES],
    header_changed: bool,
    payload: &'a [u8],
}

/// Strictly validate and canonicalize a POSIX USTAR `.tar` archive.
///
/// Guarantees:
/// - **Fail-closed validation**: rejects invalid archive lengths, missing zero EOF blocks, trailing
///   garbage after EOF, invalid USTAR magic/version, bad header checksums, non-octal or GNU
///   base-256 numeric fields, PAX/GNU extended headers (`'x'`, `'g'`, `'L'`, `'K'`, `'S'`) and
///   unsupported typeflags, `..` traversal, leading `/`, embedded NUL bytes, duplicate normalized
///   paths, truncated payloads, non-zero data block padding, and entry counts above
///   [`MAX_USTAR_ENTRIES`].
/// - **Deterministic header normalization**: sets `mtime = 0`, `uid = 0`, `gid = 0`, `uname = ""`,
///   `gname = ""`, `devmajor = 0`, `devminor = 0`, canonical `mode` (`0o0755` for dirs, `0o0777`
///   for symlinks, `0o0755` for regular files with any execute bit `0o111` else `0o0644`),
///   canonical relative path, standard `"ustar\0"` + `"00"`, and exact USTAR checksum.
/// - **Deterministic lexicographical ordering**: sorts all entries strictly by canonical UTF-8 path
///   bytes, eliminating `readdir` ordering leaks across filesystems, and terminates with exactly
///   two 512-byte zero EOF blocks.
/// - **Strict idempotence**: re-running `canonicalize_ustar_tar` on its own output ALWAYS returns
///   `changed == false`, `headers_normalized == 0`, `entries_reordered == false`, and
///   byte-identical output.
pub fn canonicalize_ustar_tar(bytes: &[u8]) -> Result<(Vec<u8>, TarCanonicalizeReport), TarCanonicalizeError> {
    let input_blake3 = blake3::hash(bytes).to_hex().to_string();
    let mut parsed = parse_ustar_archive_strict(bytes)?;

    let headers_normalized = parsed.iter().filter(|entry| entry.header_changed).count();
    parsed.sort_by(|left, right| left.canonical_path.cmp(&right.canonical_path));

    let entries_reordered = parsed.iter().enumerate().any(|(new_index, entry)| entry.original_index != new_index);

    let output = emit_canonical_tar_bytes(&parsed);
    let output_blake3 = blake3::hash(&output).to_hex().to_string();
    let changed = output.as_slice() != bytes;
    let entry_count = parsed.len();

    assert_eq!(changed, output.as_slice() != bytes);
    assert!(output.len().is_multiple_of(USTAR_BLOCK_BYTES));
    assert!(output.len() >= USTAR_EOF_BYTES);
    if !changed {
        assert_eq!(input_blake3, output_blake3);
        assert_eq!(headers_normalized, 0);
        assert!(!entries_reordered);
    }

    Ok((output, TarCanonicalizeReport {
        schema: TAR_CANONICALIZE_REPORT_SCHEMA.to_string(),
        input_blake3,
        output_blake3,
        changed,
        entry_count,
        headers_normalized,
        entries_reordered,
    }))
}

/// Build a canonical, strictly deterministic POSIX USTAR `.tar` archive
/// directly in pure `#![no_std]` Rust without invoking external `tar` binaries.
///
/// Entries may be passed in any order; the output is strictly sorted by
/// canonical UTF-8 path, uses canonical metadata (`mtime = 0`, `uid = 0`,
/// `gid = 0`, empty `uname`/`gname`, canonical modes), and is guaranteed to
/// pass [`canonicalize_ustar_tar`] with `changed == false`.
pub fn build_canonical_ustar_tar(entries: &[CanonicalTarEntry]) -> Result<Vec<u8>, TarCanonicalizeError> {
    if entries.len() > MAX_USTAR_ENTRIES {
        return Err(TarCanonicalizeError::TooManyEntries { max: MAX_USTAR_ENTRIES });
    }

    let mut seen_keys = BTreeSet::new();
    let mut ordered = BTreeMap::<String, ([u8; USTAR_BLOCK_BYTES], &[u8])>::new();

    for (entry_index, entry) in entries.iter().enumerate() {
        let (is_dir, typeflag, mode_bytes, payload, link_target): (bool, u8, &[u8; 8], &[u8], Option<&str>) =
            match &entry.kind {
                CanonicalTarEntryKind::File { data, executable } => {
                    let mode = if *executable {
                        CANONICAL_MODE_FILE_EXEC
                    } else {
                        CANONICAL_MODE_FILE_REGULAR
                    };
                    (false, b'0', mode, data.as_slice(), None)
                }
                CanonicalTarEntryKind::Directory => (true, b'5', CANONICAL_MODE_DIRECTORY, &[], None),
                CanonicalTarEntryKind::Symlink { target } => {
                    validate_link_target(target, entry_index)?;
                    (false, b'2', CANONICAL_MODE_SYMLINK, &[], Some(target.as_str()))
                }
            };

        let canonical_path = normalize_ustar_path(&entry.path, is_dir, entry_index)?;
        let dedup_key = canonical_path.trim_end_matches('/').to_string();
        if !seen_keys.insert(dedup_key) {
            return Err(TarCanonicalizeError::DuplicateEntryPath {
                entry_index,
                path: canonical_path,
            });
        }

        let header = encode_canonical_ustar_header(
            &canonical_path,
            typeflag,
            mode_bytes,
            payload.len(),
            link_target,
            entry_index,
        )?;
        let prev = ordered.insert(canonical_path, (header, payload));
        assert!(prev.is_none());
    }

    let mut total_bytes = USTAR_EOF_BYTES;
    for (_, payload) in ordered.values() {
        total_bytes = total_bytes.saturating_add(USTAR_BLOCK_BYTES).saturating_add(padded_block_len(payload.len()));
    }

    let mut output = Vec::with_capacity(total_bytes);
    for (header, payload) in ordered.into_values() {
        output.extend_from_slice(&header);
        write_payload_padded(&mut output, payload);
    }
    output.extend_from_slice(&[0u8; USTAR_EOF_BYTES]);

    assert!(output.len().is_multiple_of(USTAR_BLOCK_BYTES));
    assert!(output.len() >= USTAR_EOF_BYTES);
    Ok(output)
}

fn parse_ustar_archive_strict(bytes: &[u8]) -> Result<Vec<ParsedTarEntry<'_>>, TarCanonicalizeError> {
    if bytes.is_empty() {
        return Err(TarCanonicalizeError::InvalidArchiveLength { byte_len: 0 });
    }

    let mut offset = 0usize;
    let mut entries = Vec::new();
    let mut seen_keys = BTreeSet::new();
    let mut saw_eof = false;

    while offset < bytes.len() {
        let remaining = bytes.len().saturating_sub(offset);
        if remaining < USTAR_BLOCK_BYTES {
            return Err(TarCanonicalizeError::InvalidArchiveLength { byte_len: bytes.len() });
        }

        let block = &bytes[offset..offset.saturating_add(USTAR_BLOCK_BYTES)];
        if is_all_zero(block) {
            validate_eof_trailer(bytes, offset)?;
            saw_eof = true;
            break;
        }

        let entry_index = entries.len();
        if entry_index >= MAX_USTAR_ENTRIES {
            return Err(TarCanonicalizeError::TooManyEntries { max: MAX_USTAR_ENTRIES });
        }

        let (entry, next_offset) = parse_ustar_entry_strict(bytes, offset, entry_index, &mut seen_keys)?;
        assert!(next_offset > offset);
        entries.push(entry);
        offset = next_offset;
    }

    if !saw_eof {
        return Err(TarCanonicalizeError::MissingEofBlocks);
    }
    Ok(entries)
}

fn validate_eof_trailer(bytes: &[u8], offset: usize) -> Result<(), TarCanonicalizeError> {
    let remaining = bytes.len().saturating_sub(offset);
    if remaining < USTAR_EOF_BYTES {
        return Err(TarCanonicalizeError::MissingEofBlocks);
    }
    if !remaining.is_multiple_of(USTAR_BLOCK_BYTES) {
        return Err(TarCanonicalizeError::InvalidArchiveLength { byte_len: bytes.len() });
    }
    if let Some(rel) = bytes[offset..].iter().position(|&byte| byte != 0) {
        return Err(TarCanonicalizeError::TrailingGarbageAfterEof {
            offset: offset.saturating_add(rel),
        });
    }
    Ok(())
}

fn parse_ustar_entry_strict<'a>(
    bytes: &'a [u8],
    offset: usize,
    entry_index: usize,
    seen_keys: &mut BTreeSet<String>,
) -> Result<(ParsedTarEntry<'a>, usize), TarCanonicalizeError> {
    let header_end = offset.saturating_add(USTAR_BLOCK_BYTES);
    let block = &bytes[offset..header_end];

    validate_ustar_magic_and_version(block, entry_index, offset)?;
    validate_ustar_checksum(block, entry_index, offset)?;

    let mode = parse_octal_field(&block[100..108], true, entry_index, "mode")?;
    let _uid = parse_octal_field(&block[108..116], false, entry_index, "uid")?;
    let _gid = parse_octal_field(&block[116..124], false, entry_index, "gid")?;
    let size_u64 = parse_octal_field(&block[124..136], true, entry_index, "size")?;
    let _mtime = parse_octal_field(&block[136..148], false, entry_index, "mtime")?;
    let _devmajor = parse_octal_field(&block[329..337], false, entry_index, "devmajor")?;
    let _devminor = parse_octal_field(&block[337..345], false, entry_index, "devminor")?;

    let size_bytes = usize::try_from(size_u64).map_err(|_| TarCanonicalizeError::InvalidOctalField {
        entry_index,
        field: "size",
    })?;
    if size_u64 > MAX_USTAR_FILE_SIZE {
        return Err(TarCanonicalizeError::FileTooLargeForUstar {
            entry_index,
            size: size_bytes,
        });
    }

    let raw_typeflag = block[156];
    let classified = classify_ustar_entry(block, raw_typeflag, mode, size_bytes, entry_index)?;

    let raw_path = extract_ustar_raw_path(block, entry_index)?;
    let canonical_path = normalize_ustar_path(&raw_path, classified.is_dir, entry_index)?;
    let dedup_key = canonical_path.trim_end_matches('/').to_string();
    if !seen_keys.insert(dedup_key) {
        return Err(TarCanonicalizeError::DuplicateEntryPath {
            entry_index,
            path: canonical_path,
        });
    }

    let (payload, next_offset) = slice_payload_and_validate_padding(bytes, header_end, size_bytes, entry_index)?;
    let canonical_header = encode_canonical_ustar_header(
        &canonical_path,
        classified.canonical_typeflag,
        classified.canonical_mode,
        size_bytes,
        classified.link_target.as_deref(),
        entry_index,
    )?;
    let header_changed = canonical_header.as_slice() != block;

    Ok((
        ParsedTarEntry {
            original_index: entry_index,
            canonical_path,
            canonical_header,
            header_changed,
            payload,
        },
        next_offset,
    ))
}

fn validate_ustar_magic_and_version(
    block: &[u8],
    entry_index: usize,
    offset: usize,
) -> Result<(), TarCanonicalizeError> {
    let magic = &block[257..263];
    let version = &block[263..265];
    let valid = (magic == USTAR_MAGIC_NUL && (version == USTAR_VERSION_ZERO || version == USTAR_VERSION_NUL))
        || (magic == USTAR_MAGIC_SPACE && (version == USTAR_VERSION_SPACE || version == USTAR_VERSION_ZERO));
    if !valid {
        return Err(TarCanonicalizeError::InvalidHeaderMagic { entry_index, offset });
    }
    Ok(())
}

fn validate_ustar_checksum(block: &[u8], entry_index: usize, offset: usize) -> Result<(), TarCanonicalizeError> {
    let declared = parse_octal_field(&block[148..156], true, entry_index, "chksum")?;
    let expected = u64::from(compute_ustar_checksum(block));
    if declared != expected {
        return Err(TarCanonicalizeError::InvalidHeaderChecksum { entry_index, offset });
    }
    Ok(())
}

struct ClassifiedTarEntry {
    is_dir: bool,
    canonical_typeflag: u8,
    canonical_mode: &'static [u8; 8],
    link_target: Option<String>,
}

fn classify_ustar_entry(
    block: &[u8],
    raw_typeflag: u8,
    mode: u64,
    size_bytes: usize,
    entry_index: usize,
) -> Result<ClassifiedTarEntry, TarCanonicalizeError> {
    let link_str =
        extract_nul_terminated_utf8(&block[157..257]).ok_or(TarCanonicalizeError::InvalidLinkTarget { entry_index })?;

    match raw_typeflag {
        b'0' | 0 => {
            if !link_str.is_empty() {
                return Err(TarCanonicalizeError::InvalidLinkTarget { entry_index });
            }
            let canonical_mode = if (mode & 0o111) != 0 {
                CANONICAL_MODE_FILE_EXEC
            } else {
                CANONICAL_MODE_FILE_REGULAR
            };
            Ok(ClassifiedTarEntry {
                is_dir: false,
                canonical_typeflag: b'0',
                canonical_mode,
                link_target: None,
            })
        }
        b'5' => {
            if size_bytes != 0 {
                return Err(TarCanonicalizeError::NonZeroPayloadForSpecialEntry {
                    entry_index,
                    size: size_bytes,
                });
            }
            if !link_str.is_empty() {
                return Err(TarCanonicalizeError::InvalidLinkTarget { entry_index });
            }
            Ok(ClassifiedTarEntry {
                is_dir: true,
                canonical_typeflag: b'5',
                canonical_mode: CANONICAL_MODE_DIRECTORY,
                link_target: None,
            })
        }
        b'2' => {
            if size_bytes != 0 {
                return Err(TarCanonicalizeError::NonZeroPayloadForSpecialEntry {
                    entry_index,
                    size: size_bytes,
                });
            }
            validate_link_target(link_str, entry_index)?;
            Ok(ClassifiedTarEntry {
                is_dir: false,
                canonical_typeflag: b'2',
                canonical_mode: CANONICAL_MODE_SYMLINK,
                link_target: Some(link_str.to_string()),
            })
        }
        other => Err(TarCanonicalizeError::UnsupportedTypeFlag {
            entry_index,
            typeflag: other,
        }),
    }
}

fn extract_ustar_raw_path(block: &[u8], entry_index: usize) -> Result<String, TarCanonicalizeError> {
    let name =
        extract_nul_terminated_utf8(&block[0..100]).ok_or(TarCanonicalizeError::InvalidEntryPath { entry_index })?;
    let prefix =
        extract_nul_terminated_utf8(&block[345..500]).ok_or(TarCanonicalizeError::InvalidEntryPath { entry_index })?;

    if name.is_empty() {
        return Err(TarCanonicalizeError::InvalidEntryPath { entry_index });
    }
    if prefix.is_empty() {
        Ok(name.to_string())
    } else {
        if name.starts_with('/') {
            return Err(TarCanonicalizeError::InvalidEntryPath { entry_index });
        }
        Ok(format!("{prefix}/{name}"))
    }
}

fn extract_nul_terminated_utf8(field: &[u8]) -> Option<&str> {
    let slice = if let Some(nul_pos) = field.iter().position(|&byte| byte == 0) {
        if field[nul_pos..].iter().any(|&byte| byte != 0) {
            return None;
        }
        &field[..nul_pos]
    } else {
        field
    };
    core::str::from_utf8(slice).ok()
}

fn normalize_ustar_path(raw_path: &str, is_dir: bool, entry_index: usize) -> Result<String, TarCanonicalizeError> {
    if raw_path.is_empty()
        || raw_path.contains('\0')
        || raw_path.starts_with('/')
        || raw_path.contains('\\')
        || (!is_dir && raw_path.ends_with('/'))
    {
        return Err(TarCanonicalizeError::InvalidEntryPath { entry_index });
    }

    let mut components = Vec::new();
    for segment in raw_path.split('/') {
        if segment == ".." {
            return Err(TarCanonicalizeError::InvalidEntryPath { entry_index });
        }
        if segment.is_empty() || segment == "." {
            continue;
        }
        components.push(segment);
    }
    if components.is_empty() {
        return Err(TarCanonicalizeError::InvalidEntryPath { entry_index });
    }

    let mut canonical = components.join("/");
    if is_dir {
        canonical.push('/');
    }
    let _ = split_ustar_path(&canonical, entry_index)?;
    assert!(!canonical.starts_with('/'));
    assert!(!canonical.contains('\0'));
    Ok(canonical)
}

fn validate_link_target(target: &str, entry_index: usize) -> Result<(), TarCanonicalizeError> {
    if target.is_empty() || target.contains('\0') || target.len() > USTAR_LINKNAME_MAX_BYTES {
        return Err(TarCanonicalizeError::InvalidLinkTarget { entry_index });
    }
    Ok(())
}

fn split_ustar_path(path: &str, entry_index: usize) -> Result<(&str, &str), TarCanonicalizeError> {
    if path.len() <= USTAR_NAME_MAX_BYTES {
        return Ok(("", path));
    }
    let search_end = path.len().min(USTAR_PREFIX_MAX_BYTES.saturating_add(1));
    let mut candidate = None;
    for (idx, &byte) in path.as_bytes()[..search_end].iter().enumerate() {
        if byte == b'/' {
            let prefix_len = idx;
            let name_start = idx.saturating_add(1);
            let name_len = path.len().saturating_sub(name_start);
            if prefix_len > 0
                && prefix_len <= USTAR_PREFIX_MAX_BYTES
                && name_len > 0
                && name_len <= USTAR_NAME_MAX_BYTES
            {
                candidate = Some((&path[..idx], &path[name_start..]));
            }
        }
    }
    candidate.ok_or(TarCanonicalizeError::PathTooLongForUstar { entry_index })
}

fn slice_payload_and_validate_padding(
    bytes: &[u8],
    payload_start: usize,
    size_bytes: usize,
    entry_index: usize,
) -> Result<(&[u8], usize), TarCanonicalizeError> {
    let remaining_bytes = bytes.len().saturating_sub(payload_start);
    let payload_end = payload_start.checked_add(size_bytes).filter(|&end| end <= bytes.len()).ok_or(
        TarCanonicalizeError::TruncatedPayload {
            entry_index,
            declared_size: size_bytes,
            remaining_bytes,
        },
    )?;
    let padded_len = padded_block_len(size_bytes);
    let block_end = payload_start.checked_add(padded_len).filter(|&end| end <= bytes.len()).ok_or(
        TarCanonicalizeError::TruncatedPayload {
            entry_index,
            declared_size: size_bytes,
            remaining_bytes,
        },
    )?;

    if let Some(rel) = bytes[payload_end..block_end].iter().position(|&byte| byte != 0) {
        return Err(TarCanonicalizeError::NonZeroPadding {
            entry_index,
            offset: payload_end.saturating_add(rel),
        });
    }

    Ok((&bytes[payload_start..payload_end], block_end))
}

fn parse_octal_field(
    field: &[u8],
    required: bool,
    entry_index: usize,
    field_name: &'static str,
) -> Result<u64, TarCanonicalizeError> {
    if let Some(&first) = field.first()
        && (first & 0x80) != 0
    {
        return Err(TarCanonicalizeError::InvalidOctalField {
            entry_index,
            field: field_name,
        });
    }

    let mut idx = 0usize;
    while idx < field.len() && field[idx] == b' ' {
        idx = idx.saturating_add(1);
    }

    let mut value = 0u64;
    let mut digits = 0usize;
    while idx < field.len() && (b'0'..=b'7').contains(&field[idx]) {
        let digit = u64::from(field[idx] - b'0');
        value = value.checked_mul(8).and_then(|acc| acc.checked_add(digit)).ok_or(
            TarCanonicalizeError::InvalidOctalField {
                entry_index,
                field: field_name,
            },
        )?;
        digits = digits.saturating_add(1);
        idx = idx.saturating_add(1);
    }

    while idx < field.len() {
        if field[idx] != 0 && field[idx] != b' ' {
            return Err(TarCanonicalizeError::InvalidOctalField {
                entry_index,
                field: field_name,
            });
        }
        idx = idx.saturating_add(1);
    }

    if digits == 0 {
        if required {
            return Err(TarCanonicalizeError::InvalidOctalField {
                entry_index,
                field: field_name,
            });
        }
        return Ok(0);
    }
    Ok(value)
}

fn encode_canonical_ustar_header(
    canonical_path: &str,
    typeflag: u8,
    mode_bytes: &[u8; 8],
    size_bytes: usize,
    link_target: Option<&str>,
    entry_index: usize,
) -> Result<[u8; USTAR_BLOCK_BYTES], TarCanonicalizeError> {
    let (prefix, name) = split_ustar_path(canonical_path, entry_index)?;
    let size_u64 = u64::try_from(size_bytes).map_err(|_| TarCanonicalizeError::FileTooLargeForUstar {
        entry_index,
        size: size_bytes,
    })?;
    if size_u64 > MAX_USTAR_FILE_SIZE {
        return Err(TarCanonicalizeError::FileTooLargeForUstar {
            entry_index,
            size: size_bytes,
        });
    }

    let mut header = [0u8; USTAR_BLOCK_BYTES];
    header[0..name.len()].copy_from_slice(name.as_bytes());
    header[100..108].copy_from_slice(mode_bytes);
    header[108..116].copy_from_slice(CANONICAL_ZERO_OCTAL_8);
    header[116..124].copy_from_slice(CANONICAL_ZERO_OCTAL_8);
    let size_field = format!("{size_u64:011o}\0");
    assert_eq!(size_field.len(), 12);
    header[124..136].copy_from_slice(size_field.as_bytes());
    header[136..148].copy_from_slice(CANONICAL_MTIME);
    header[148..156].copy_from_slice(b"        ");
    header[156] = typeflag;
    if let Some(target) = link_target {
        assert!(target.len() <= USTAR_LINKNAME_MAX_BYTES);
        header[157..157usize.saturating_add(target.len())].copy_from_slice(target.as_bytes());
    }
    header[257..263].copy_from_slice(USTAR_MAGIC_NUL);
    header[263..265].copy_from_slice(USTAR_VERSION_ZERO);
    header[329..337].copy_from_slice(CANONICAL_ZERO_OCTAL_8);
    header[337..345].copy_from_slice(CANONICAL_ZERO_OCTAL_8);
    if !prefix.is_empty() {
        header[345..345usize.saturating_add(prefix.len())].copy_from_slice(prefix.as_bytes());
    }

    let checksum = compute_ustar_checksum(&header);
    let chksum_field = format!("{checksum:06o}\0 ");
    assert_eq!(chksum_field.len(), 8);
    header[148..156].copy_from_slice(chksum_field.as_bytes());

    assert_eq!(compute_ustar_checksum(&header), checksum);
    Ok(header)
}

fn compute_ustar_checksum(block: &[u8]) -> u32 {
    assert_eq!(block.len(), USTAR_BLOCK_BYTES);
    let mut sum = 0u32;
    for (idx, &byte) in block.iter().enumerate() {
        let effective = if (148..156).contains(&idx) { b' ' } else { byte };
        sum = sum.saturating_add(u32::from(effective));
    }
    sum
}

fn emit_canonical_tar_bytes(entries: &[ParsedTarEntry<'_>]) -> Vec<u8> {
    let mut capacity = USTAR_EOF_BYTES;
    for entry in entries {
        capacity = capacity.saturating_add(USTAR_BLOCK_BYTES).saturating_add(padded_block_len(entry.payload.len()));
    }
    let mut output = Vec::with_capacity(capacity);
    for entry in entries {
        output.extend_from_slice(&entry.canonical_header);
        write_payload_padded(&mut output, entry.payload);
    }
    output.extend_from_slice(&[0u8; USTAR_EOF_BYTES]);
    output
}

fn write_payload_padded(output: &mut Vec<u8>, payload: &[u8]) {
    output.extend_from_slice(payload);
    let rem = payload.len() % USTAR_BLOCK_BYTES;
    if rem != 0 {
        let pad = USTAR_BLOCK_BYTES.saturating_sub(rem);
        output.resize(output.len().saturating_add(pad), 0u8);
    }
}

fn padded_block_len(size: usize) -> usize {
    let rem = size % USTAR_BLOCK_BYTES;
    if rem == 0 {
        size
    } else {
        size.saturating_add(USTAR_BLOCK_BYTES.saturating_sub(rem))
    }
}

fn is_all_zero(block: &[u8]) -> bool {
    block.iter().all(|&byte| byte == 0)
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    struct RawTarEntrySpec<'a> {
        name: &'a str,
        prefix: &'a str,
        mode: u32,
        uid: u32,
        gid: u32,
        mtime: u64,
        typeflag: u8,
        linkname: &'a str,
        magic: &'a [u8; 6],
        version: &'a [u8; 2],
        uname: &'a str,
        gname: &'a str,
        devmajor: &'a [u8; 8],
        devminor: &'a [u8; 8],
        payload: &'a [u8],
    }

    impl<'a> RawTarEntrySpec<'a> {
        fn file(name: &'a str, payload: &'a [u8]) -> Self {
            Self {
                name,
                prefix: "",
                mode: 0o644,
                uid: 1000,
                gid: 100,
                mtime: 1_700_000_000,
                typeflag: b'0',
                linkname: "",
                magic: USTAR_MAGIC_NUL,
                version: USTAR_VERSION_ZERO,
                uname: "alice",
                gname: "staff",
                devmajor: b"0000001\0",
                devminor: b"0000002\0",
                payload,
            }
        }
    }

    fn make_raw_ustar_header(spec: &RawTarEntrySpec<'_>) -> [u8; USTAR_BLOCK_BYTES] {
        let mut h = [0u8; USTAR_BLOCK_BYTES];
        h[0..spec.name.len()].copy_from_slice(spec.name.as_bytes());
        h[100..108].copy_from_slice(format!("{:07o}\0", spec.mode).as_bytes());
        h[108..116].copy_from_slice(format!("{:07o}\0", spec.uid).as_bytes());
        h[116..124].copy_from_slice(format!("{:07o}\0", spec.gid).as_bytes());
        h[124..136].copy_from_slice(format!("{:011o}\0", spec.payload.len()).as_bytes());
        h[136..148].copy_from_slice(format!("{:011o}\0", spec.mtime).as_bytes());
        h[148..156].copy_from_slice(b"        ");
        h[156] = spec.typeflag;
        h[157..157 + spec.linkname.len()].copy_from_slice(spec.linkname.as_bytes());
        h[257..263].copy_from_slice(spec.magic);
        h[263..265].copy_from_slice(spec.version);
        h[265..265 + spec.uname.len()].copy_from_slice(spec.uname.as_bytes());
        h[297..297 + spec.gname.len()].copy_from_slice(spec.gname.as_bytes());
        h[329..337].copy_from_slice(spec.devmajor);
        h[337..345].copy_from_slice(spec.devminor);
        h[345..345 + spec.prefix.len()].copy_from_slice(spec.prefix.as_bytes());
        let sum = compute_ustar_checksum(&h);
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    fn make_raw_ustar_archive(entries: &[RawTarEntrySpec<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        for spec in entries {
            out.extend_from_slice(&make_raw_ustar_header(spec));
            write_payload_padded(&mut out, spec.payload);
        }
        out.extend_from_slice(&[0u8; USTAR_EOF_BYTES]);
        out
    }

    #[test]
    fn normalizes_metadata_modes_and_order_to_identical_blake3_and_is_strictly_idempotent() {
        let mut a1 = RawTarEntrySpec::file("./src/lib.rs", b"pub fn answer() -> u32 { 42 }\n");
        a1.mode = 0o600;
        a1.uid = 1000;
        a1.gid = 1000;
        a1.mtime = 1_700_000_111;
        a1.uname = "alice";
        a1.gname = "users";

        let mut a2 = RawTarEntrySpec::file("Cargo.toml", b"[package]\nname = \"demo\"\n");
        a2.mode = 0o640;
        a2.uid = 1000;
        a2.gid = 1000;
        a2.mtime = 1_700_000_222;
        a2.uname = "alice";
        a2.gname = "users";

        let mut b1 = RawTarEntrySpec::file("Cargo.toml", b"[package]\nname = \"demo\"\n");
        b1.mode = 0o644;
        b1.uid = 0;
        b1.gid = 0;
        b1.mtime = 1_900_000_999;
        b1.uname = "root";
        b1.gname = "wheel";
        b1.magic = USTAR_MAGIC_SPACE;
        b1.version = USTAR_VERSION_SPACE;
        b1.devmajor = &[0u8; 8];
        b1.devminor = &[0u8; 8];

        let mut b2 = RawTarEntrySpec::file("src//lib.rs", b"pub fn answer() -> u32 { 42 }\n");
        b2.mode = 0o100644;
        b2.uid = 501;
        b2.gid = 20;
        b2.mtime = 1_850_000_333;
        b2.uname = "bob";
        b2.gname = "staff";
        b2.typeflag = 0; // legacy NUL regular file typeflag

        let mut archive_a = make_raw_ustar_archive(&[a1, a2]);
        // Extra GNU-style trailing zero blocks on archive A must also normalize to 2 zero blocks.
        archive_a.extend_from_slice(&[0u8; USTAR_BLOCK_BYTES * 4]);
        let archive_b = make_raw_ustar_archive(&[b1, b2]);

        assert!(has_ustar_tar_header(&archive_a));
        assert!(has_ustar_tar_header(&archive_b));
        assert_ne!(archive_a, archive_b);

        let (canon_a, report_a) = canonicalize_ustar_tar(&archive_a).expect("canonicalize archive_a");
        let (canon_b, report_b) = canonicalize_ustar_tar(&archive_b).expect("canonicalize archive_b");

        assert_eq!(report_a.schema, TAR_CANONICALIZE_REPORT_SCHEMA);
        assert!(report_a.changed);
        assert_eq!(report_a.entry_count, 2);
        assert_eq!(report_a.headers_normalized, 2);
        assert!(report_a.entries_reordered);

        assert!(report_b.changed);
        assert_eq!(report_b.entry_count, 2);
        assert_eq!(report_b.headers_normalized, 2);
        assert!(!report_b.entries_reordered);

        assert_eq!(canon_a, canon_b);
        assert_eq!(report_a.output_blake3, report_b.output_blake3);

        // Strict idempotence on second pass.
        let (second_pass, report_second) = canonicalize_ustar_tar(&canon_a).expect("second pass");
        assert_eq!(second_pass, canon_a);
        assert!(!report_second.changed);
        assert_eq!(report_second.headers_normalized, 0);
        assert!(!report_second.entries_reordered);
        assert_eq!(report_second.input_blake3, report_second.output_blake3);
        assert_eq!(report_second.entry_count, 2);

        // Verify canonical header fields directly.
        assert_eq!(&canon_a[0..10], b"Cargo.toml");
        assert_eq!(&canon_a[100..108], CANONICAL_MODE_FILE_REGULAR);
        assert_eq!(&canon_a[108..116], CANONICAL_ZERO_OCTAL_8);
        assert_eq!(&canon_a[116..124], CANONICAL_ZERO_OCTAL_8);
        assert_eq!(&canon_a[136..148], CANONICAL_MTIME);
        assert_eq!(canon_a[156], b'0');
        assert_eq!(&canon_a[257..263], USTAR_MAGIC_NUL);
        assert_eq!(&canon_a[263..265], USTAR_VERSION_ZERO);
        assert!(canon_a[265..329].iter().all(|&b| b == 0));
        assert_eq!(&canon_a[329..337], CANONICAL_ZERO_OCTAL_8);
        assert_eq!(&canon_a[337..345], CANONICAL_ZERO_OCTAL_8);
    }

    #[test]
    fn preserves_executable_bit_and_round_trips_directories_symlinks_and_ustar_prefix() {
        let mut exec_file = RawTarEntrySpec::file("bin/tool", b"#!/usr/bin/env nu\n");
        exec_file.mode = 0o711; // non-canonical exec mode -> 0o0755

        let mut regular_file = RawTarEntrySpec::file("share/readme.txt", b"hello\n");
        regular_file.mode = 0o600; // non-exec mode -> 0o0644

        let mut dir_entry = RawTarEntrySpec::file("bin", &[]);
        dir_entry.typeflag = b'5';
        dir_entry.mode = 0o700; // dir -> 0o0755 and suffixed with '/'

        let mut symlink_entry = RawTarEntrySpec::file("bin/current", &[]);
        symlink_entry.typeflag = b'2';
        symlink_entry.mode = 0o755; // symlink -> 0o0777
        symlink_entry.linkname = "tool";

        // Long path (> 100 bytes) exercising USTAR prefix + name joining and canonical splitting.
        let long_prefix = "deep/nested/closure/prefix/component/segment_alpha/segment_beta/segment_gamma";
        let long_name = "module_delta/sub_epsilon/very_long_canonical_source_file_name.rs";
        assert!(long_prefix.len() + 1 + long_name.len() > USTAR_NAME_MAX_BYTES);
        let mut long_entry = RawTarEntrySpec::file(long_name, b"pub const LONG: bool = true;\n");
        long_entry.prefix = long_prefix;
        long_entry.mode = 0o644;

        let raw = make_raw_ustar_archive(&[symlink_entry, exec_file, long_entry, regular_file, dir_entry]);
        let (canonical, report) = canonicalize_ustar_tar(&raw).expect("canonicalize mixed entries");
        assert!(report.changed);
        assert!(report.entries_reordered);
        assert_eq!(report.entry_count, 5);

        // Build identical bundle directly via `build_canonical_ustar_tar` -> 100% bit-for-bit match!
        let direct = build_canonical_ustar_tar(&[
            CanonicalTarEntry::file("share/readme.txt", b"hello\n".to_vec(), false),
            CanonicalTarEntry::directory("bin"),
            CanonicalTarEntry::symlink("bin/current", "tool"),
            CanonicalTarEntry::file("bin/tool", b"#!/usr/bin/env nu\n".to_vec(), true),
            CanonicalTarEntry::file(
                format!("{long_prefix}/{long_name}"),
                b"pub const LONG: bool = true;\n".to_vec(),
                false,
            ),
        ])
        .expect("build direct canonical tar");
        assert_eq!(canonical, direct);

        // Verify direct build is strictly idempotent under `canonicalize_ustar_tar`.
        let (again, report_again) = canonicalize_ustar_tar(&direct).expect("canonicalize direct");
        assert_eq!(again, direct);
        assert!(!report_again.changed);
        assert_eq!(report_again.headers_normalized, 0);
        assert!(!report_again.entries_reordered);

        // Verify exact mode fields for sorted entries:
        // 0: "bin/" (dir -> 0000755\0, 0 data blocks)
        // 1: "bin/current" (symlink -> 0000777\0, 0 data blocks)
        // 2: "bin/tool" (exec file -> 0000755\0, 1 data block)
        // 3: "<long_prefix>/<long_name>" (regular file -> 0000644\0, 1 data block)
        // 4: "share/readme.txt" (regular file -> 0000644\0, 1 data block)
        let h0 = &direct[0..512];
        assert_eq!(&h0[0..4], b"bin/");
        assert_eq!(h0[156], b'5');
        assert_eq!(&h0[100..108], CANONICAL_MODE_DIRECTORY);

        let h1 = &direct[512..1024];
        assert_eq!(&h1[0..11], b"bin/current");
        assert_eq!(h1[156], b'2');
        assert_eq!(&h1[100..108], CANONICAL_MODE_SYMLINK);
        assert_eq!(&h1[157..161], b"tool");

        let h2 = &direct[1024..1536];
        assert_eq!(&h2[0..8], b"bin/tool");
        assert_eq!(h2[156], b'0');
        assert_eq!(&h2[100..108], CANONICAL_MODE_FILE_EXEC);

        let h4 = &direct[3072..3584];
        assert_eq!(&h4[0..16], b"share/readme.txt");
        assert_eq!(h4[156], b'0');
        assert_eq!(&h4[100..108], CANONICAL_MODE_FILE_REGULAR);
    }

    #[test]
    fn empty_tar_builds_and_canonicalizes_idempotently() {
        let empty = build_canonical_ustar_tar(&[]).expect("empty tar");
        assert_eq!(empty.len(), USTAR_EOF_BYTES);
        assert!(!has_ustar_tar_header(&empty));
        let (canon, report) = canonicalize_ustar_tar(&empty).expect("canonicalize empty");
        assert_eq!(canon, empty);
        assert!(!report.changed);
        assert_eq!(report.entry_count, 0);
        assert_eq!(report.headers_normalized, 0);
        assert!(!report.entries_reordered);
    }

    #[test]
    fn fails_closed_on_bad_checksum_traversal_absolute_duplicate_truncated_and_extended_headers() {
        // 1. Bad header checksum.
        let mut bad_chksum = make_raw_ustar_archive(&[RawTarEntrySpec::file("a.txt", b"ok")]);
        bad_chksum[150] = if bad_chksum[150] == b'0' { b'1' } else { b'0' };
        assert!(matches!(
            canonicalize_ustar_tar(&bad_chksum),
            Err(TarCanonicalizeError::InvalidHeaderChecksum {
                entry_index: 0,
                offset: 0
            })
        ));

        // 2. `..` path traversal.
        let traversal = make_raw_ustar_archive(&[RawTarEntrySpec::file("a/../escape.txt", b"x")]);
        assert!(matches!(
            canonicalize_ustar_tar(&traversal),
            Err(TarCanonicalizeError::InvalidEntryPath { entry_index: 0 })
        ));
        assert!(matches!(
            build_canonical_ustar_tar(&[CanonicalTarEntry::file("../escape.txt", b"x".to_vec(), false)]),
            Err(TarCanonicalizeError::InvalidEntryPath { entry_index: 0 })
        ));

        // 3. Absolute path `/etc/passwd`.
        let absolute = make_raw_ustar_archive(&[RawTarEntrySpec::file("/etc/passwd", b"root")]);
        assert!(matches!(
            canonicalize_ustar_tar(&absolute),
            Err(TarCanonicalizeError::InvalidEntryPath { entry_index: 0 })
        ));
        assert!(matches!(
            build_canonical_ustar_tar(&[CanonicalTarEntry::file("/etc/passwd", b"root".to_vec(), false)]),
            Err(TarCanonicalizeError::InvalidEntryPath { entry_index: 0 })
        ));

        // 4. Embedded NUL byte smuggling in name field.
        let mut nul_smuggle = make_raw_ustar_archive(&[RawTarEntrySpec::file("safe.txt", b"x")]);
        nul_smuggle[20] = b'Z';
        let sum = compute_ustar_checksum(&nul_smuggle[0..512]);
        nul_smuggle[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        assert!(matches!(
            canonicalize_ustar_tar(&nul_smuggle),
            Err(TarCanonicalizeError::InvalidEntryPath { entry_index: 0 })
        ));
        assert!(matches!(
            build_canonical_ustar_tar(&[CanonicalTarEntry::file("a\0b", b"x".to_vec(), false)]),
            Err(TarCanonicalizeError::InvalidEntryPath { entry_index: 0 })
        ));

        // 5. Duplicate normalized paths (`./dup.txt` and `dup.txt`).
        let dup = make_raw_ustar_archive(&[
            RawTarEntrySpec::file("./dup.txt", b"first"),
            RawTarEntrySpec::file("dup.txt", b"second"),
        ]);
        assert!(matches!(
            canonicalize_ustar_tar(&dup),
            Err(TarCanonicalizeError::DuplicateEntryPath { entry_index: 1, .. })
        ));

        // 6. Truncated payload.
        let mut truncated = make_raw_ustar_archive(&[RawTarEntrySpec::file("big.bin", &[0xAB; 600])]);
        truncated.truncate(512 + 300);
        assert!(matches!(
            canonicalize_ustar_tar(&truncated),
            Err(TarCanonicalizeError::TruncatedPayload {
                entry_index: 0,
                declared_size: 600,
                remaining_bytes: 300,
            })
        ));

        // 7. PAX ('x') and GNU longname ('L') extended headers rejected fail-closed.
        let mut pax = RawTarEntrySpec::file("PaxHeaders/file", b"30 mtime=1700000000.123\n");
        pax.typeflag = b'x';
        let pax_tar = make_raw_ustar_archive(&[pax]);
        assert!(matches!(
            canonicalize_ustar_tar(&pax_tar),
            Err(TarCanonicalizeError::UnsupportedTypeFlag {
                entry_index: 0,
                typeflag: b'x',
            })
        ));

        let mut gnu_long = RawTarEntrySpec::file("././@LongLink", b"very/long/path\0");
        gnu_long.typeflag = b'L';
        let gnu_tar = make_raw_ustar_archive(&[gnu_long]);
        assert!(matches!(
            canonicalize_ustar_tar(&gnu_tar),
            Err(TarCanonicalizeError::UnsupportedTypeFlag {
                entry_index: 0,
                typeflag: b'L',
            })
        ));

        // 8. Non-USTAR magic, missing EOF blocks, and trailing garbage after EOF.
        assert!(matches!(
            canonicalize_ustar_tar(b""),
            Err(TarCanonicalizeError::InvalidArchiveLength { byte_len: 0 })
        ));
        assert!(matches!(
            canonicalize_ustar_tar(&[0u8; USTAR_BLOCK_BYTES]),
            Err(TarCanonicalizeError::MissingEofBlocks)
        ));
        let mut garbage_after_eof = make_raw_ustar_archive(&[RawTarEntrySpec::file("ok.txt", b"ok")]);
        garbage_after_eof.extend_from_slice(&[0u8; USTAR_BLOCK_BYTES]);
        let last = garbage_after_eof.len() - 1;
        garbage_after_eof[last] = 0xFF;
        assert!(matches!(
            canonicalize_ustar_tar(&garbage_after_eof),
            Err(TarCanonicalizeError::TrailingGarbageAfterEof { .. })
        ));

        // 9. Over-bound entry count fails closed.
        let too_many: Vec<CanonicalTarEntry> = (0..=MAX_USTAR_ENTRIES)
            .map(|idx| CanonicalTarEntry::file(format!("f{idx:05}"), vec![], false))
            .collect();
        assert!(matches!(
            build_canonical_ustar_tar(&too_many),
            Err(TarCanonicalizeError::TooManyEntries { max: MAX_USTAR_ENTRIES })
        ));
    }
}
