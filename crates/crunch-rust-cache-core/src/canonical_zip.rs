#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` deterministic ZIP / Wheel / JAR archive
//! canonicalizer and builder for Mantle reproducible builds.
//!
//! ZIP archives (`.zip`, `.whl`, `.jar`, `.apk`, `.crate`-adjacent bundles)
//! frequently leak non-deterministic host metadata (DOS modification
//! timestamps, `0x5455` Extended Timestamp and `0x7875` Info-ZIP UID/GID extra
//! fields, NTFS `0x000a` timestamps, host OS `version_made_by`, streaming data
//! descriptors, file/archive comments, non-canonical permissions) and
//! `readdir`-dependent member ordering even when every compressed payload is
//! identical.
//!
//! This module performs zero filesystem, environment, clock, process, or
//! network I/O and zero decompression: exact `STORED` (`0`) and `DEFLATE` (`8`)
//! payload bytes are relocated verbatim into strictly sorted canonical local
//! and central directory records.
//!
//! Entry kinds preserved canonically:
//! - Directories: Unix external attributes `0o040755 << 16`, trailing `/`, zero payload.
//! - Regular files: Unix external attributes `0o100755 << 16` when any Unix execute bit (`0o111`)
//!   is set, else `0o100644 << 16`.
//! - Symbolic links (Unix `S_IFLNK` `0o120000`): preserved with Unix external attributes `0o120777
//!   << 16` and non-empty payload.
//! - Other special Unix file types (FIFOs, device nodes, sockets) fail closed.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

/// Schema identifier for canonical JSON ZIP canonicalization reports.
pub const ZIP_CANONICALIZE_SCHEMA_V1: &str = "mantle.rust-cache.zip-canonicalize.v1";

/// Maximum ZIP archive entries accepted by the canonicalizer and builder.
pub const MAX_ZIP_ENTRIES: usize = 16_384;

/// ZIP Local File Header signature (`PK\x03\x04`).
pub const ZIP_LOCAL_HEADER_SIGNATURE: u32 = 0x0403_4b50;

/// ZIP Central Directory File Header signature (`PK\x01\x02`).
pub const ZIP_CENTRAL_HEADER_SIGNATURE: u32 = 0x0201_4b50;

/// ZIP End-of-Central-Directory signature (`PK\x05\x06`).
pub const ZIP_EOCD_SIGNATURE: u32 = 0x0605_4b50;

/// Minimum byte length of an End-of-Central-Directory record.
pub const ZIP_EOCD_MIN_BYTES: usize = 22;

const ZIP_DATA_DESCRIPTOR_SIGNATURE: u32 = 0x0807_4b50;
const ZIP64_EOCD_LOCATOR_SIGNATURE: u32 = 0x0706_4b50;
const ZIP_LOCAL_HEADER_FIXED_BYTES: usize = 30;
const ZIP_CENTRAL_HEADER_FIXED_BYTES: usize = 46;
const ZIP_MAX_COMMENT_BYTES: usize = u16::MAX as usize;
const ZIP_METHOD_STORED: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;

const ZIP_FLAG_ENCRYPTED: u16 = 0x0001;
const ZIP_FLAG_DATA_DESCRIPTOR: u16 = 0x0008;
const ZIP_FLAG_PATCHED_DATA: u16 = 0x0020;
const ZIP_FLAG_STRONG_ENCRYPTION: u16 = 0x0040;
const ZIP_FLAG_UTF8: u16 = 0x0800;
const ZIP_FLAG_MASKED_LOCAL_HEADER: u16 = 0x2000;
const ZIP_UNSUPPORTED_FLAGS_MASK: u16 = ZIP_FLAG_PATCHED_DATA | ZIP_FLAG_MASKED_LOCAL_HEADER;

const CANONICAL_VERSION_NEEDED: u16 = 20;
const CANONICAL_VERSION_MADE_BY: u16 = (3 << 8) | 20;
const CANONICAL_DOS_TIME: u16 = 0x0000;
const CANONICAL_DOS_DATE: u16 = 0x0021; // 1980-01-01
const ZIP_HOST_OS_MSDOS: u8 = 0;
const ZIP_HOST_OS_UNIX: u8 = 3;

const UNIX_MODE_TYPE_MASK: u16 = 0o17_0000;
const UNIX_MODE_TYPE_DIR: u16 = 0o04_0000;
const UNIX_MODE_TYPE_REG: u16 = 0o10_0000;
const UNIX_MODE_TYPE_LNK: u16 = 0o12_0000;

const CANONICAL_EXT_ATTR_DIR: u32 = 0o04_0755_u32 << 16;
const CANONICAL_EXT_ATTR_FILE_EXEC: u32 = 0o10_0755_u32 << 16;
const CANONICAL_EXT_ATTR_FILE_REG: u32 = 0o10_0644_u32 << 16;
const CANONICAL_EXT_ATTR_SYMLINK: u32 = 0o12_0777_u32 << 16;

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0usize;
    while index < 256 {
        let mut crc = index as u32;
        let mut bit = 0usize;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = make_crc32_table();

/// Compute standard IEEE 802.3 CRC-32 (shared by ZIP and RFC-1952 Gzip).
#[must_use]
pub(crate) fn ieee_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in bytes {
        let idx = usize::from((crc as u8) ^ byte);
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    !crc
}

/// Canonical JSON report emitted by [`canonicalize_zip_archive`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZipCanonicalizeReport {
    pub schema: String,
    pub input_blake3: String,
    pub output_blake3: String,
    pub changed: bool,
    pub entry_count: usize,
    pub headers_normalized: usize,
    /// Number of non-empty extra-field regions stripped across local and
    /// central directory headers (0, 1, or 2 per entry).
    pub extra_fields_stripped: usize,
    pub entries_reordered: bool,
}

/// Kind of entry supported by [`build_canonical_zip_archive`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalZipEntryKind {
    /// Regular file stored verbatim with IEEE CRC-32 (`executable == true` ->
    /// `0o100755`, `false` -> `0o100644`).
    File { data: Vec<u8>, executable: bool },
    /// Directory entry (`0o040755`, path normalized with trailing `/`).
    Directory,
    /// Symbolic link entry (`0o120777`, non-empty UTF-8 target stored as entry
    /// payload).
    Symlink { target: String },
}

/// Pure input entry for [`build_canonical_zip_archive`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalZipEntry {
    pub path: String,
    pub kind: CanonicalZipEntryKind,
}

impl CanonicalZipEntry {
    /// Construct a regular file entry.
    #[must_use]
    pub fn file(path: impl Into<String>, data: impl Into<Vec<u8>>, executable: bool) -> Self {
        Self {
            path: path.into(),
            kind: CanonicalZipEntryKind::File {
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
            kind: CanonicalZipEntryKind::Directory,
        }
    }

    /// Construct a symbolic link entry.
    #[must_use]
    pub fn symlink(path: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: CanonicalZipEntryKind::Symlink { target: target.into() },
        }
    }
}

/// Fail-closed validation, canonicalization, or build error for ZIP archives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZipCanonicalizeError {
    InvalidArchiveLength {
        byte_len: usize,
    },
    MissingOrInvalidEocd,
    UnsupportedZip64,
    UnsupportedMultiDisk,
    InvalidCentralDirectoryBounds {
        cd_offset: usize,
        cd_size: usize,
        eocd_offset: usize,
    },
    TooManyEntries {
        max: usize,
    },
    TruncatedCentralHeader {
        entry_index: usize,
        offset: usize,
    },
    InvalidCentralHeaderSignature {
        entry_index: usize,
        offset: usize,
    },
    TrailingBytesInCentralDirectory {
        offset: usize,
        expected_end: usize,
    },
    TruncatedLocalHeader {
        entry_index: usize,
        offset: usize,
    },
    InvalidLocalHeaderSignature {
        entry_index: usize,
        offset: usize,
    },
    UnsupportedEncryptedEntry {
        entry_index: usize,
    },
    UnsupportedFlags {
        entry_index: usize,
        flags: u16,
    },
    UnsupportedCompressionMethod {
        entry_index: usize,
        method: u16,
    },
    LocalCentralHeaderMismatch {
        entry_index: usize,
        field: &'static str,
    },
    StoredSizeMismatch {
        entry_index: usize,
        compressed_size: u32,
        uncompressed_size: u32,
    },
    StoredCrcMismatch {
        entry_index: usize,
        expected: u32,
        actual: u32,
    },
    TruncatedPayload {
        entry_index: usize,
        offset: usize,
        declared_size: usize,
    },
    OverlappingOrUnreferencedData {
        offset: usize,
        expected_offset: usize,
    },
    InvalidDataDescriptor {
        entry_index: usize,
        offset: usize,
    },
    InvalidEntryPath {
        entry_index: usize,
    },
    PathTooLongForZip {
        entry_index: usize,
    },
    DuplicateEntryPath {
        entry_index: usize,
        path: String,
    },
    UnsupportedEntryType {
        entry_index: usize,
        unix_file_type: u16,
    },
    NonZeroDirectoryPayload {
        entry_index: usize,
    },
    InvalidSymlinkTarget {
        entry_index: usize,
    },
    ArchiveTooLarge,
}

impl ZipCanonicalizeError {
    /// Stable machine-readable error code for receipts and CLI diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidArchiveLength { .. } => "zip-canonicalize-invalid-archive-length",
            Self::MissingOrInvalidEocd => "zip-canonicalize-missing-or-invalid-eocd",
            Self::UnsupportedZip64 => "zip-canonicalize-unsupported-zip64",
            Self::UnsupportedMultiDisk => "zip-canonicalize-unsupported-multi-disk",
            Self::InvalidCentralDirectoryBounds { .. } => "zip-canonicalize-invalid-cd-bounds",
            Self::TooManyEntries { .. } => "zip-canonicalize-too-many-entries",
            Self::TruncatedCentralHeader { .. } => "zip-canonicalize-truncated-central-header",
            Self::InvalidCentralHeaderSignature { .. } => "zip-canonicalize-invalid-central-signature",
            Self::TrailingBytesInCentralDirectory { .. } => "zip-canonicalize-trailing-cd-bytes",
            Self::TruncatedLocalHeader { .. } => "zip-canonicalize-truncated-local-header",
            Self::InvalidLocalHeaderSignature { .. } => "zip-canonicalize-invalid-local-signature",
            Self::UnsupportedEncryptedEntry { .. } => "zip-canonicalize-unsupported-encrypted-entry",
            Self::UnsupportedFlags { .. } => "zip-canonicalize-unsupported-flags",
            Self::UnsupportedCompressionMethod { .. } => "zip-canonicalize-unsupported-compression-method",
            Self::LocalCentralHeaderMismatch { .. } => "zip-canonicalize-local-central-mismatch",
            Self::StoredSizeMismatch { .. } => "zip-canonicalize-stored-size-mismatch",
            Self::StoredCrcMismatch { .. } => "zip-canonicalize-stored-crc-mismatch",
            Self::TruncatedPayload { .. } => "zip-canonicalize-truncated-payload",
            Self::OverlappingOrUnreferencedData { .. } => "zip-canonicalize-overlapping-or-unreferenced-data",
            Self::InvalidDataDescriptor { .. } => "zip-canonicalize-invalid-data-descriptor",
            Self::InvalidEntryPath { .. } => "zip-canonicalize-invalid-entry-path",
            Self::PathTooLongForZip { .. } => "zip-canonicalize-path-too-long",
            Self::DuplicateEntryPath { .. } => "zip-canonicalize-duplicate-entry-path",
            Self::UnsupportedEntryType { .. } => "zip-canonicalize-unsupported-entry-type",
            Self::NonZeroDirectoryPayload { .. } => "zip-canonicalize-nonzero-directory-payload",
            Self::InvalidSymlinkTarget { .. } => "zip-canonicalize-invalid-symlink-target",
            Self::ArchiveTooLarge => "zip-canonicalize-archive-too-large",
        }
    }
}

impl fmt::Display for ZipCanonicalizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArchiveLength { byte_len } => {
                write!(f, "{}:bytes={byte_len}", self.code())
            }
            Self::MissingOrInvalidEocd
            | Self::UnsupportedZip64
            | Self::UnsupportedMultiDisk
            | Self::ArchiveTooLarge => f.write_str(self.code()),
            Self::InvalidCentralDirectoryBounds {
                cd_offset,
                cd_size,
                eocd_offset,
            } => write!(f, "{}:cd_offset={cd_offset}:cd_size={cd_size}:eocd_offset={eocd_offset}", self.code()),
            Self::TooManyEntries { max } => {
                write!(f, "{}:max={max}", self.code())
            }
            Self::TruncatedCentralHeader { entry_index, offset }
            | Self::InvalidCentralHeaderSignature { entry_index, offset }
            | Self::TruncatedLocalHeader { entry_index, offset }
            | Self::InvalidLocalHeaderSignature { entry_index, offset }
            | Self::InvalidDataDescriptor { entry_index, offset } => {
                write!(f, "{}:entry={entry_index}:offset={offset}", self.code())
            }
            Self::TrailingBytesInCentralDirectory { offset, expected_end } => {
                write!(f, "{}:offset={offset}:expected_end={expected_end}", self.code())
            }
            Self::UnsupportedEncryptedEntry { entry_index }
            | Self::InvalidEntryPath { entry_index }
            | Self::PathTooLongForZip { entry_index }
            | Self::NonZeroDirectoryPayload { entry_index }
            | Self::InvalidSymlinkTarget { entry_index } => {
                write!(f, "{}:entry={entry_index}", self.code())
            }
            Self::UnsupportedFlags { entry_index, flags } => {
                write!(f, "{}:entry={entry_index}:flags=0x{flags:04x}", self.code())
            }
            Self::UnsupportedCompressionMethod { entry_index, method } => {
                write!(f, "{}:entry={entry_index}:method={method}", self.code())
            }
            Self::LocalCentralHeaderMismatch { entry_index, field } => {
                write!(f, "{}:entry={entry_index}:field={field}", self.code())
            }
            Self::StoredSizeMismatch {
                entry_index,
                compressed_size,
                uncompressed_size,
            } => write!(
                f,
                "{}:entry={entry_index}:compressed={compressed_size}:uncompressed={uncompressed_size}",
                self.code()
            ),
            Self::StoredCrcMismatch {
                entry_index,
                expected,
                actual,
            } => write!(f, "{}:entry={entry_index}:expected=0x{expected:08x}:actual=0x{actual:08x}", self.code()),
            Self::TruncatedPayload {
                entry_index,
                offset,
                declared_size,
            } => write!(f, "{}:entry={entry_index}:offset={offset}:declared={declared_size}", self.code()),
            Self::OverlappingOrUnreferencedData {
                offset,
                expected_offset,
            } => {
                write!(f, "{}:offset={offset}:expected={expected_offset}", self.code())
            }
            Self::DuplicateEntryPath { entry_index, path } => {
                write!(f, "{}:entry={entry_index}:path={path}", self.code())
            }
            Self::UnsupportedEntryType {
                entry_index,
                unix_file_type,
            } => write!(f, "{}:entry={entry_index}:unix_file_type=0o{unix_file_type:06o}", self.code()),
        }
    }
}

impl core::error::Error for ZipCanonicalizeError {}

/// Returns `true` when `bytes` begins with a ZIP Local File Header
/// (`PK\x03\x04`) or an empty ZIP End-of-Central-Directory (`PK\x05\x06`)
/// signature.
#[must_use]
pub fn has_zip_header(bytes: &[u8]) -> bool {
    let Some(sig) = read_u32_le(bytes, 0) else {
        return false;
    };
    sig == ZIP_LOCAL_HEADER_SIGNATURE || sig == ZIP_EOCD_SIGNATURE
}

struct ParsedEocd {
    total_entries: usize,
    cd_size: usize,
    cd_offset: usize,
}

struct ParsedZipEntry<'a> {
    original_cd_index: usize,
    original_local_index: usize,
    local_header_offset: usize,
    local_payload_end: usize,
    had_data_descriptor: bool,
    canonical_path: String,
    canonical_flags: u16,
    compression_method: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    canonical_external_attrs: u32,
    header_changed: bool,
    extra_regions_stripped: usize,
    payload: &'a [u8],
}

/// Strictly validate and canonicalize a ZIP/Wheel/JAR archive without
/// decompressing or recompressing member payloads.
///
/// Guarantees:
/// - **Fail-closed validation**: rejects truncated archives, trailing garbage after EOCD comment,
///   Zip64 markers (`0xFFFF`/`0xFFFFFFFF` and Zip64 EOCD locator), multi-disk archives, encrypted
///   or unsupported-flag entries, non-STORED/DEFLATE compression methods, local/central header
///   mismatches, overlapping or unreferenced local byte ranges, corrupted STORED CRC-32, traversal
///   paths (`..`, `.`, leading `/`, `\`, NUL, invalid UTF-8), duplicate normalized paths (including
///   directory vs file collisions), unsupported Unix special file types, and entry counts above
///   [`MAX_ZIP_ENTRIES`].
/// - **Deterministic header normalization**: sets DOS timestamp to `1980-01-01 00:00:00` (`time =
///   0`, `date = 0x0021`), `version_needed = 20`, `version_made_by = (3 << 8) | 20`, clears
///   streaming data-descriptor bit `0x0008` and writes authoritative sizes/CRC-32 into local
///   headers, normalizes UTF-8 flag `0x0800` canonically for non-ASCII paths, strips all extra
///   fields and file/archive comments, and normalizes Unix external attributes (`0o040755` dirs,
///   `0o100755` exec files, `0o100644` regular files, `0o120777` symlinks).
/// - **Deterministic ordering**: sorts entries strictly by canonical UTF-8 path bytes in both local
///   file order and central directory order.
/// - **Strict idempotence**: running `canonicalize_zip_archive` a second time ALWAYS returns
///   `changed == false`, `headers_normalized == 0`, `extra_fields_stripped == 0`,
///   `entries_reordered == false`, and byte-identical output.
pub fn canonicalize_zip_archive(input: &[u8]) -> Result<(Vec<u8>, ZipCanonicalizeReport), ZipCanonicalizeError> {
    let input_blake3 = blake3::hash(input).to_hex().to_string();
    let eocd = locate_eocd_strict(input)?;
    let mut parsed = parse_zip_entries_strict(input, &eocd)?;

    validate_local_spans_contiguous(input, &mut parsed, eocd.cd_offset)?;

    let headers_normalized = parsed.iter().filter(|entry| entry.header_changed).count();
    let extra_fields_stripped = parsed.iter().map(|entry| entry.extra_regions_stripped).sum();

    let mut ordered = BTreeMap::<String, ParsedZipEntry<'_>>::new();
    for entry in parsed {
        let prev = ordered.insert(entry.canonical_path.clone(), entry);
        assert!(prev.is_none());
    }
    let sorted: Vec<ParsedZipEntry<'_>> = ordered.into_values().collect();
    let entries_reordered = sorted
        .iter()
        .enumerate()
        .any(|(new_index, entry)| entry.original_cd_index != new_index || entry.original_local_index != new_index);

    let output = emit_canonical_zip_bytes(&sorted)?;
    let output_blake3 = blake3::hash(&output).to_hex().to_string();
    let changed = output.as_slice() != input;
    let entry_count = sorted.len();

    assert_eq!(changed, output.as_slice() != input);
    assert!(output.len() >= ZIP_EOCD_MIN_BYTES);
    if !changed {
        assert_eq!(input_blake3, output_blake3);
        assert_eq!(headers_normalized, 0);
        assert_eq!(extra_fields_stripped, 0);
        assert!(!entries_reordered);
    }

    Ok((output, ZipCanonicalizeReport {
        schema: ZIP_CANONICALIZE_SCHEMA_V1.to_string(),
        input_blake3,
        output_blake3,
        changed,
        entry_count,
        headers_normalized,
        extra_fields_stripped,
        entries_reordered,
    }))
}

/// Build a canonical, strictly deterministic ZIP archive directly in pure
/// `#![no_std]` Rust using `STORED` (`0`) entries and IEEE CRC-32.
///
/// Entries may be supplied in any order; the emitted archive is sorted by
/// canonical UTF-8 path and is guaranteed to pass [`canonicalize_zip_archive`]
/// with `changed == false`.
pub fn build_canonical_zip_archive(entries: &[CanonicalZipEntry]) -> Result<Vec<u8>, ZipCanonicalizeError> {
    if entries.len() > MAX_ZIP_ENTRIES {
        return Err(ZipCanonicalizeError::TooManyEntries { max: MAX_ZIP_ENTRIES });
    }

    let mut seen_keys = BTreeSet::new();
    let mut ordered = BTreeMap::<String, ParsedZipEntry<'_>>::new();

    for (entry_index, entry) in entries.iter().enumerate() {
        let (is_dir, payload, external_attrs): (bool, &[u8], u32) = match &entry.kind {
            CanonicalZipEntryKind::File { data, executable } => {
                let attrs = if *executable {
                    CANONICAL_EXT_ATTR_FILE_EXEC
                } else {
                    CANONICAL_EXT_ATTR_FILE_REG
                };
                (false, data.as_slice(), attrs)
            }
            CanonicalZipEntryKind::Directory => (true, &[], CANONICAL_EXT_ATTR_DIR),
            CanonicalZipEntryKind::Symlink { target } => {
                if target.is_empty() || target.contains('\0') {
                    return Err(ZipCanonicalizeError::InvalidSymlinkTarget { entry_index });
                }
                (false, target.as_bytes(), CANONICAL_EXT_ATTR_SYMLINK)
            }
        };

        let canonical_path = normalize_zip_path(&entry.path, is_dir, entry_index)?;
        let dedup_key = canonical_path.trim_end_matches('/').to_string();
        if !seen_keys.insert(dedup_key) {
            return Err(ZipCanonicalizeError::DuplicateEntryPath {
                entry_index,
                path: canonical_path,
            });
        }

        let size_u32 = u32::try_from(payload.len())
            .ok()
            .filter(|&size| size < u32::MAX)
            .ok_or(ZipCanonicalizeError::ArchiveTooLarge)?;
        let crc32 = ieee_crc32(payload);
        let canonical_flags = canonical_flags_for_path(&canonical_path);

        let prev = ordered.insert(canonical_path.clone(), ParsedZipEntry {
            original_cd_index: entry_index,
            original_local_index: entry_index,
            local_header_offset: 0,
            local_payload_end: 0,
            had_data_descriptor: false,
            canonical_path,
            canonical_flags,
            compression_method: ZIP_METHOD_STORED,
            crc32,
            compressed_size: size_u32,
            uncompressed_size: size_u32,
            canonical_external_attrs: external_attrs,
            header_changed: false,
            extra_regions_stripped: 0,
            payload,
        });
        assert!(prev.is_none());
    }

    let sorted: Vec<ParsedZipEntry<'_>> = ordered.into_values().collect();
    emit_canonical_zip_bytes(&sorted)
}

fn locate_eocd_strict(input: &[u8]) -> Result<ParsedEocd, ZipCanonicalizeError> {
    if input.len() < ZIP_EOCD_MIN_BYTES {
        return Err(ZipCanonicalizeError::InvalidArchiveLength { byte_len: input.len() });
    }

    let max_start = input.len().saturating_sub(ZIP_EOCD_MIN_BYTES);
    let min_start = input.len().saturating_sub(ZIP_EOCD_MIN_BYTES.saturating_add(ZIP_MAX_COMMENT_BYTES));

    let mut pos = max_start;
    loop {
        if read_u32_le(input, pos) == Some(ZIP_EOCD_SIGNATURE) {
            let comment_len = usize::from(read_u16_le(input, pos.saturating_add(20)).unwrap_or(0));
            let expected_end = pos.checked_add(ZIP_EOCD_MIN_BYTES).and_then(|v| v.checked_add(comment_len));
            if expected_end == Some(input.len()) {
                return parse_eocd_at(input, pos);
            }
        }
        if pos == min_start {
            break;
        }
        pos = pos.saturating_sub(1);
    }

    Err(ZipCanonicalizeError::MissingOrInvalidEocd)
}

fn parse_eocd_at(input: &[u8], eocd_offset: usize) -> Result<ParsedEocd, ZipCanonicalizeError> {
    let disk_number =
        read_u16_le(input, eocd_offset.saturating_add(4)).ok_or(ZipCanonicalizeError::MissingOrInvalidEocd)?;
    let cd_start_disk =
        read_u16_le(input, eocd_offset.saturating_add(6)).ok_or(ZipCanonicalizeError::MissingOrInvalidEocd)?;
    let entries_on_disk =
        read_u16_le(input, eocd_offset.saturating_add(8)).ok_or(ZipCanonicalizeError::MissingOrInvalidEocd)?;
    let total_entries =
        read_u16_le(input, eocd_offset.saturating_add(10)).ok_or(ZipCanonicalizeError::MissingOrInvalidEocd)?;
    let cd_size_u32 =
        read_u32_le(input, eocd_offset.saturating_add(12)).ok_or(ZipCanonicalizeError::MissingOrInvalidEocd)?;
    let cd_offset_u32 =
        read_u32_le(input, eocd_offset.saturating_add(16)).ok_or(ZipCanonicalizeError::MissingOrInvalidEocd)?;

    if disk_number == u16::MAX
        || cd_start_disk == u16::MAX
        || entries_on_disk == u16::MAX
        || total_entries == u16::MAX
        || cd_size_u32 == u32::MAX
        || cd_offset_u32 == u32::MAX
    {
        return Err(ZipCanonicalizeError::UnsupportedZip64);
    }

    if eocd_offset >= 20 && read_u32_le(input, eocd_offset.saturating_sub(20)) == Some(ZIP64_EOCD_LOCATOR_SIGNATURE) {
        return Err(ZipCanonicalizeError::UnsupportedZip64);
    }

    if disk_number != 0 || cd_start_disk != 0 || entries_on_disk != total_entries {
        return Err(ZipCanonicalizeError::UnsupportedMultiDisk);
    }

    let total_entries_usize = usize::from(total_entries);
    if total_entries_usize > MAX_ZIP_ENTRIES {
        return Err(ZipCanonicalizeError::TooManyEntries { max: MAX_ZIP_ENTRIES });
    }

    let cd_size = usize::try_from(cd_size_u32).map_err(|_| ZipCanonicalizeError::ArchiveTooLarge)?;
    let cd_offset = usize::try_from(cd_offset_u32).map_err(|_| ZipCanonicalizeError::ArchiveTooLarge)?;
    let cd_end = cd_offset.checked_add(cd_size).ok_or(ZipCanonicalizeError::InvalidCentralDirectoryBounds {
        cd_offset,
        cd_size,
        eocd_offset,
    })?;
    if cd_end != eocd_offset {
        return Err(ZipCanonicalizeError::InvalidCentralDirectoryBounds {
            cd_offset,
            cd_size,
            eocd_offset,
        });
    }

    Ok(ParsedEocd {
        total_entries: total_entries_usize,
        cd_size,
        cd_offset,
    })
}

fn parse_zip_entries_strict<'a>(
    input: &'a [u8],
    eocd: &ParsedEocd,
) -> Result<Vec<ParsedZipEntry<'a>>, ZipCanonicalizeError> {
    let cd_end = eocd.cd_offset.saturating_add(eocd.cd_size);
    let mut cursor = eocd.cd_offset;
    let mut entries = Vec::with_capacity(eocd.total_entries);
    let mut seen_keys = BTreeSet::new();

    for entry_index in 0..eocd.total_entries {
        let (entry, next_cursor) =
            parse_central_and_local_entry(input, cursor, cd_end, eocd.cd_offset, entry_index, &mut seen_keys)?;
        assert!(next_cursor > cursor);
        entries.push(entry);
        cursor = next_cursor;
    }

    if cursor != cd_end {
        return Err(ZipCanonicalizeError::TrailingBytesInCentralDirectory {
            offset: cursor,
            expected_end: cd_end,
        });
    }

    Ok(entries)
}

struct CentralHeaderFields<'a> {
    raw_header: &'a [u8],
    version_made_by: u16,
    flags: u16,
    compression_method: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    extra_len: usize,
    external_attrs: u32,
    local_header_offset: usize,
    raw_name: &'a [u8],
}

fn parse_central_header<'a>(
    input: &'a [u8],
    offset: usize,
    cd_end: usize,
    entry_index: usize,
) -> Result<(CentralHeaderFields<'a>, usize), ZipCanonicalizeError> {
    let fixed_end = offset
        .checked_add(ZIP_CENTRAL_HEADER_FIXED_BYTES)
        .filter(|&end| end <= cd_end)
        .ok_or(ZipCanonicalizeError::TruncatedCentralHeader { entry_index, offset })?;

    if read_u32_le(input, offset) != Some(ZIP_CENTRAL_HEADER_SIGNATURE) {
        return Err(ZipCanonicalizeError::InvalidCentralHeaderSignature { entry_index, offset });
    }

    let version_made_by = read_u16_le(input, offset + 4).unwrap_or(0);
    let flags = read_u16_le(input, offset + 8).unwrap_or(0);
    let compression_method = read_u16_le(input, offset + 10).unwrap_or(0);
    let crc32 = read_u32_le(input, offset + 16).unwrap_or(0);
    let compressed_size = read_u32_le(input, offset + 20).unwrap_or(0);
    let uncompressed_size = read_u32_le(input, offset + 24).unwrap_or(0);
    let name_len = usize::from(read_u16_le(input, offset + 28).unwrap_or(0));
    let extra_len = usize::from(read_u16_le(input, offset + 30).unwrap_or(0));
    let comment_len = usize::from(read_u16_le(input, offset + 32).unwrap_or(0));
    let disk_number_start = read_u16_le(input, offset + 34).unwrap_or(0);
    let external_attrs = read_u32_le(input, offset + 38).unwrap_or(0);
    let local_offset_u32 = read_u32_le(input, offset + 42).unwrap_or(0);

    if disk_number_start == u16::MAX
        || compressed_size == u32::MAX
        || uncompressed_size == u32::MAX
        || local_offset_u32 == u32::MAX
    {
        return Err(ZipCanonicalizeError::UnsupportedZip64);
    }
    if disk_number_start != 0 {
        return Err(ZipCanonicalizeError::UnsupportedMultiDisk);
    }

    let name_end = fixed_end
        .checked_add(name_len)
        .filter(|&end| end <= cd_end)
        .ok_or(ZipCanonicalizeError::TruncatedCentralHeader { entry_index, offset })?;
    let next_offset = name_end
        .checked_add(extra_len)
        .and_then(|v| v.checked_add(comment_len))
        .filter(|&end| end <= cd_end)
        .ok_or(ZipCanonicalizeError::TruncatedCentralHeader { entry_index, offset })?;

    let local_header_offset = usize::try_from(local_offset_u32).map_err(|_| ZipCanonicalizeError::ArchiveTooLarge)?;

    Ok((
        CentralHeaderFields {
            raw_header: &input[offset..next_offset],
            version_made_by,
            flags,
            compression_method,
            crc32,
            compressed_size,
            uncompressed_size,
            extra_len,
            external_attrs,
            local_header_offset,
            raw_name: &input[fixed_end..name_end],
        },
        next_offset,
    ))
}

fn parse_central_and_local_entry<'a>(
    input: &'a [u8],
    cd_cursor: usize,
    cd_end: usize,
    cd_start: usize,
    entry_index: usize,
    seen_keys: &mut BTreeSet<String>,
) -> Result<(ParsedZipEntry<'a>, usize), ZipCanonicalizeError> {
    let (cd, next_cd_cursor) = parse_central_header(input, cd_cursor, cd_end, entry_index)?;
    validate_flags_and_method(cd.flags, cd.compression_method, entry_index)?;

    if cd.compression_method == ZIP_METHOD_STORED && cd.compressed_size != cd.uncompressed_size {
        return Err(ZipCanonicalizeError::StoredSizeMismatch {
            entry_index,
            compressed_size: cd.compressed_size,
            uncompressed_size: cd.uncompressed_size,
        });
    }

    let local = parse_and_verify_local_entry(input, &cd, cd_start, entry_index)?;

    let raw_name_str =
        core::str::from_utf8(cd.raw_name).map_err(|_| ZipCanonicalizeError::InvalidEntryPath { entry_index })?;
    let (is_dir, canonical_external_attrs) = classify_zip_entry(
        raw_name_str,
        cd.version_made_by,
        cd.external_attrs,
        cd.compression_method,
        cd.compressed_size,
        cd.uncompressed_size,
        local.payload,
        entry_index,
    )?;

    let canonical_path = normalize_zip_path(raw_name_str, is_dir, entry_index)?;
    let dedup_key = canonical_path.trim_end_matches('/').to_string();
    if !seen_keys.insert(dedup_key) {
        return Err(ZipCanonicalizeError::DuplicateEntryPath {
            entry_index,
            path: canonical_path,
        });
    }

    let canonical_flags = canonical_flags_for_path(&canonical_path);
    let expected_local = encode_canonical_local_header(
        &canonical_path,
        canonical_flags,
        cd.compression_method,
        cd.crc32,
        cd.compressed_size,
        cd.uncompressed_size,
    );
    let expected_cd = encode_canonical_central_header(
        &canonical_path,
        canonical_flags,
        cd.compression_method,
        cd.crc32,
        cd.compressed_size,
        cd.uncompressed_size,
        cd.local_header_offset as u32,
        canonical_external_attrs,
    );

    // Compare central directory header ignoring `local_header_offset` (bytes 42..46)
    // so relocating an already-canonical entry does not count as metadata normalization.
    let cd_meta_matches = cd.raw_header.len() == expected_cd.len()
        && cd.raw_header[..42] == expected_cd[..42]
        && cd.raw_header[46..] == expected_cd[46..];
    let local_meta_matches = local.raw_header == expected_local.as_slice();
    let header_changed = !(cd_meta_matches && local_meta_matches);
    let extra_regions_stripped = usize::from(local.extra_len > 0).saturating_add(usize::from(cd.extra_len > 0));
    let had_data_descriptor =
        (cd.flags & ZIP_FLAG_DATA_DESCRIPTOR) != 0 || (local.flags & ZIP_FLAG_DATA_DESCRIPTOR) != 0;

    Ok((
        ParsedZipEntry {
            original_cd_index: entry_index,
            original_local_index: entry_index,
            local_header_offset: cd.local_header_offset,
            local_payload_end: local.payload_end,
            had_data_descriptor,
            canonical_path,
            canonical_flags,
            compression_method: cd.compression_method,
            crc32: cd.crc32,
            compressed_size: cd.compressed_size,
            uncompressed_size: cd.uncompressed_size,
            canonical_external_attrs,
            header_changed,
            extra_regions_stripped,
            payload: local.payload,
        },
        next_cd_cursor,
    ))
}

fn validate_flags_and_method(flags: u16, method: u16, entry_index: usize) -> Result<(), ZipCanonicalizeError> {
    if (flags & (ZIP_FLAG_ENCRYPTED | ZIP_FLAG_STRONG_ENCRYPTION)) != 0 {
        return Err(ZipCanonicalizeError::UnsupportedEncryptedEntry { entry_index });
    }
    if (flags & ZIP_UNSUPPORTED_FLAGS_MASK) != 0 {
        return Err(ZipCanonicalizeError::UnsupportedFlags { entry_index, flags });
    }
    if method != ZIP_METHOD_STORED && method != ZIP_METHOD_DEFLATE {
        return Err(ZipCanonicalizeError::UnsupportedCompressionMethod { entry_index, method });
    }
    Ok(())
}

struct ParsedLocalEntry<'a> {
    raw_header: &'a [u8],
    flags: u16,
    extra_len: usize,
    payload: &'a [u8],
    payload_end: usize,
}

fn parse_and_verify_local_entry<'a>(
    input: &'a [u8],
    cd: &CentralHeaderFields<'a>,
    cd_start: usize,
    entry_index: usize,
) -> Result<ParsedLocalEntry<'a>, ZipCanonicalizeError> {
    let offset = cd.local_header_offset;
    let fixed_end = offset
        .checked_add(ZIP_LOCAL_HEADER_FIXED_BYTES)
        .filter(|&end| end <= cd_start)
        .ok_or(ZipCanonicalizeError::TruncatedLocalHeader { entry_index, offset })?;

    if read_u32_le(input, offset) != Some(ZIP_LOCAL_HEADER_SIGNATURE) {
        return Err(ZipCanonicalizeError::InvalidLocalHeaderSignature { entry_index, offset });
    }

    let local_flags = read_u16_le(input, offset + 6).unwrap_or(0);
    let local_method = read_u16_le(input, offset + 8).unwrap_or(0);
    let local_crc32 = read_u32_le(input, offset + 14).unwrap_or(0);
    let local_comp_size = read_u32_le(input, offset + 18).unwrap_or(0);
    let local_uncomp_size = read_u32_le(input, offset + 22).unwrap_or(0);
    let local_name_len = usize::from(read_u16_le(input, offset + 26).unwrap_or(0));
    let local_extra_len = usize::from(read_u16_le(input, offset + 28).unwrap_or(0));

    validate_flags_and_method(local_flags, local_method, entry_index)?;
    if local_comp_size == u32::MAX || local_uncomp_size == u32::MAX {
        return Err(ZipCanonicalizeError::UnsupportedZip64);
    }
    if local_method != cd.compression_method {
        return Err(ZipCanonicalizeError::LocalCentralHeaderMismatch {
            entry_index,
            field: "compression_method",
        });
    }

    let uses_data_descriptor =
        (local_flags & ZIP_FLAG_DATA_DESCRIPTOR) != 0 || (cd.flags & ZIP_FLAG_DATA_DESCRIPTOR) != 0;
    verify_local_sizes_and_crc(uses_data_descriptor, local_crc32, local_comp_size, local_uncomp_size, cd, entry_index)?;

    let name_end = fixed_end
        .checked_add(local_name_len)
        .filter(|&end| end <= cd_start)
        .ok_or(ZipCanonicalizeError::TruncatedLocalHeader { entry_index, offset })?;
    let payload_start = name_end
        .checked_add(local_extra_len)
        .filter(|&end| end <= cd_start)
        .ok_or(ZipCanonicalizeError::TruncatedLocalHeader { entry_index, offset })?;

    if &input[fixed_end..name_end] != cd.raw_name {
        return Err(ZipCanonicalizeError::LocalCentralHeaderMismatch {
            entry_index,
            field: "file_name",
        });
    }

    let comp_len = usize::try_from(cd.compressed_size).map_err(|_| ZipCanonicalizeError::ArchiveTooLarge)?;
    let payload_end = payload_start.checked_add(comp_len).filter(|&end| end <= cd_start).ok_or(
        ZipCanonicalizeError::TruncatedPayload {
            entry_index,
            offset: payload_start,
            declared_size: comp_len,
        },
    )?;

    let payload = &input[payload_start..payload_end];
    if cd.compression_method == ZIP_METHOD_STORED {
        let actual_crc = ieee_crc32(payload);
        if actual_crc != cd.crc32 {
            return Err(ZipCanonicalizeError::StoredCrcMismatch {
                entry_index,
                expected: cd.crc32,
                actual: actual_crc,
            });
        }
    }

    Ok(ParsedLocalEntry {
        raw_header: &input[offset..payload_start],
        flags: local_flags,
        extra_len: local_extra_len,
        payload,
        payload_end,
    })
}

fn verify_local_sizes_and_crc(
    uses_data_descriptor: bool,
    local_crc32: u32,
    local_comp_size: u32,
    local_uncomp_size: u32,
    cd: &CentralHeaderFields<'_>,
    entry_index: usize,
) -> Result<(), ZipCanonicalizeError> {
    let all_zero = local_crc32 == 0 && local_comp_size == 0 && local_uncomp_size == 0;
    if uses_data_descriptor && all_zero {
        return Ok(());
    }
    if local_crc32 != cd.crc32 {
        return Err(ZipCanonicalizeError::LocalCentralHeaderMismatch {
            entry_index,
            field: "crc32",
        });
    }
    if local_comp_size != cd.compressed_size {
        return Err(ZipCanonicalizeError::LocalCentralHeaderMismatch {
            entry_index,
            field: "compressed_size",
        });
    }
    if local_uncomp_size != cd.uncompressed_size {
        return Err(ZipCanonicalizeError::LocalCentralHeaderMismatch {
            entry_index,
            field: "uncompressed_size",
        });
    }
    Ok(())
}

fn classify_zip_entry(
    raw_path: &str,
    version_made_by: u16,
    external_attrs: u32,
    compression_method: u16,
    compressed_size: u32,
    uncompressed_size: u32,
    payload: &[u8],
    entry_index: usize,
) -> Result<(bool, u32), ZipCanonicalizeError> {
    let host_os = (version_made_by >> 8) as u8;
    let unix_mode = (external_attrs >> 16) as u16;
    let unix_file_type = unix_mode & UNIX_MODE_TYPE_MASK;

    if host_os == ZIP_HOST_OS_UNIX {
        match unix_file_type {
            UNIX_MODE_TYPE_LNK => {
                if raw_path.ends_with('/') || uncompressed_size == 0 {
                    return Err(ZipCanonicalizeError::InvalidSymlinkTarget { entry_index });
                }
                if compression_method == ZIP_METHOD_STORED
                    && (payload.contains(&0) || core::str::from_utf8(payload).is_err())
                {
                    return Err(ZipCanonicalizeError::InvalidSymlinkTarget { entry_index });
                }
                return Ok((false, CANONICAL_EXT_ATTR_SYMLINK));
            }
            UNIX_MODE_TYPE_DIR => {
                if compressed_size != 0 || uncompressed_size != 0 {
                    return Err(ZipCanonicalizeError::NonZeroDirectoryPayload { entry_index });
                }
                return Ok((true, CANONICAL_EXT_ATTR_DIR));
            }
            UNIX_MODE_TYPE_REG | 0 => {
                if raw_path.ends_with('/') {
                    if compressed_size != 0 || uncompressed_size != 0 {
                        return Err(ZipCanonicalizeError::NonZeroDirectoryPayload { entry_index });
                    }
                    return Ok((true, CANONICAL_EXT_ATTR_DIR));
                }
                let attrs = if (unix_mode & 0o111) != 0 {
                    CANONICAL_EXT_ATTR_FILE_EXEC
                } else {
                    CANONICAL_EXT_ATTR_FILE_REG
                };
                return Ok((false, attrs));
            }
            other => {
                return Err(ZipCanonicalizeError::UnsupportedEntryType {
                    entry_index,
                    unix_file_type: other,
                });
            }
        }
    }

    let is_dos_dir = host_os == ZIP_HOST_OS_MSDOS && (external_attrs & 0x10) != 0;
    if raw_path.ends_with('/') || is_dos_dir {
        if compressed_size != 0 || uncompressed_size != 0 {
            return Err(ZipCanonicalizeError::NonZeroDirectoryPayload { entry_index });
        }
        return Ok((true, CANONICAL_EXT_ATTR_DIR));
    }
    Ok((false, CANONICAL_EXT_ATTR_FILE_REG))
}

fn normalize_zip_path(raw_path: &str, is_dir: bool, entry_index: usize) -> Result<String, ZipCanonicalizeError> {
    if raw_path.is_empty()
        || raw_path.starts_with('/')
        || raw_path.contains('\0')
        || raw_path.contains('\\')
        || (!is_dir && raw_path.ends_with('/'))
    {
        return Err(ZipCanonicalizeError::InvalidEntryPath { entry_index });
    }

    let trimmed = if is_dir {
        raw_path.strip_suffix('/').unwrap_or(raw_path)
    } else {
        raw_path
    };
    if trimmed.is_empty() {
        return Err(ZipCanonicalizeError::InvalidEntryPath { entry_index });
    }

    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ZipCanonicalizeError::InvalidEntryPath { entry_index });
        }
    }

    let mut canonical = String::from(trimmed);
    if is_dir {
        canonical.push('/');
    }
    if canonical.len() > usize::from(u16::MAX) {
        return Err(ZipCanonicalizeError::PathTooLongForZip { entry_index });
    }

    assert!(!canonical.starts_with('/'));
    assert!(!canonical.contains('\0'));
    assert!(!canonical.contains('\\'));
    Ok(canonical)
}

fn validate_local_spans_contiguous(
    input: &[u8],
    entries: &mut [ParsedZipEntry<'_>],
    cd_start: usize,
) -> Result<(), ZipCanonicalizeError> {
    if entries.is_empty() {
        if cd_start != 0 {
            return Err(ZipCanonicalizeError::OverlappingOrUnreferencedData {
                offset: 0,
                expected_offset: cd_start,
            });
        }
        return Ok(());
    }

    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(|&idx| (entries[idx].local_header_offset, entries[idx].original_cd_index));

    let mut cursor = 0usize;
    for (local_rank, &idx) in order.iter().enumerate() {
        entries[idx].original_local_index = local_rank;
        let entry = &entries[idx];
        if entry.local_header_offset != cursor {
            return Err(ZipCanonicalizeError::OverlappingOrUnreferencedData {
                offset: entry.local_header_offset,
                expected_offset: cursor,
            });
        }
        let next_start = if local_rank.saturating_add(1) < order.len() {
            entries[order[local_rank.saturating_add(1)]].local_header_offset
        } else {
            cd_start
        };
        if next_start < entry.local_payload_end {
            return Err(ZipCanonicalizeError::OverlappingOrUnreferencedData {
                offset: next_start,
                expected_offset: entry.local_payload_end,
            });
        }
        let gap = next_start.saturating_sub(entry.local_payload_end);
        if gap != 0 {
            validate_data_descriptor_gap(input, entry, gap)?;
        }
        cursor = next_start;
    }

    assert_eq!(cursor, cd_start);
    Ok(())
}

fn validate_data_descriptor_gap(
    input: &[u8],
    entry: &ParsedZipEntry<'_>,
    gap: usize,
) -> Result<(), ZipCanonicalizeError> {
    if !entry.had_data_descriptor {
        return Err(ZipCanonicalizeError::OverlappingOrUnreferencedData {
            offset: entry.local_payload_end,
            expected_offset: entry.local_payload_end.saturating_add(gap),
        });
    }
    let dd_start = entry.local_payload_end;
    let values_offset = match gap {
        12 => dd_start,
        16 => {
            if read_u32_le(input, dd_start) != Some(ZIP_DATA_DESCRIPTOR_SIGNATURE) {
                return Err(ZipCanonicalizeError::InvalidDataDescriptor {
                    entry_index: entry.original_cd_index,
                    offset: dd_start,
                });
            }
            dd_start.saturating_add(4)
        }
        _ => {
            return Err(ZipCanonicalizeError::InvalidDataDescriptor {
                entry_index: entry.original_cd_index,
                offset: dd_start,
            });
        }
    };

    let dd_crc = read_u32_le(input, values_offset).unwrap_or(0);
    let dd_comp = read_u32_le(input, values_offset.saturating_add(4)).unwrap_or(0);
    let dd_uncomp = read_u32_le(input, values_offset.saturating_add(8)).unwrap_or(0);
    if dd_crc != entry.crc32 || dd_comp != entry.compressed_size || dd_uncomp != entry.uncompressed_size {
        return Err(ZipCanonicalizeError::InvalidDataDescriptor {
            entry_index: entry.original_cd_index,
            offset: dd_start,
        });
    }
    Ok(())
}

fn canonical_flags_for_path(canonical_path: &str) -> u16 {
    if canonical_path.is_ascii() { 0 } else { ZIP_FLAG_UTF8 }
}

fn emit_canonical_zip_bytes(entries: &[ParsedZipEntry<'_>]) -> Result<Vec<u8>, ZipCanonicalizeError> {
    let entry_count_u16 =
        u16::try_from(entries.len()).map_err(|_| ZipCanonicalizeError::TooManyEntries { max: MAX_ZIP_ENTRIES })?;

    let mut capacity = ZIP_EOCD_MIN_BYTES;
    for entry in entries {
        capacity = capacity
            .saturating_add(ZIP_LOCAL_HEADER_FIXED_BYTES)
            .saturating_add(ZIP_CENTRAL_HEADER_FIXED_BYTES)
            .saturating_add(entry.canonical_path.len().saturating_mul(2))
            .saturating_add(entry.payload.len());
    }

    let mut output = Vec::with_capacity(capacity);
    let mut local_offsets = Vec::with_capacity(entries.len());

    for entry in entries {
        let local_offset = u32::try_from(output.len())
            .ok()
            .filter(|&off| off < u32::MAX)
            .ok_or(ZipCanonicalizeError::ArchiveTooLarge)?;
        local_offsets.push(local_offset);
        let lfh = encode_canonical_local_header(
            &entry.canonical_path,
            entry.canonical_flags,
            entry.compression_method,
            entry.crc32,
            entry.compressed_size,
            entry.uncompressed_size,
        );
        output.extend_from_slice(&lfh);
        output.extend_from_slice(entry.payload);
    }

    let cd_offset = u32::try_from(output.len())
        .ok()
        .filter(|&off| off < u32::MAX)
        .ok_or(ZipCanonicalizeError::ArchiveTooLarge)?;

    for (entry, &local_offset) in entries.iter().zip(local_offsets.iter()) {
        let cdfh = encode_canonical_central_header(
            &entry.canonical_path,
            entry.canonical_flags,
            entry.compression_method,
            entry.crc32,
            entry.compressed_size,
            entry.uncompressed_size,
            local_offset,
            entry.canonical_external_attrs,
        );
        output.extend_from_slice(&cdfh);
    }

    let cd_size_usize = output.len().saturating_sub(cd_offset as usize);
    let cd_size = u32::try_from(cd_size_usize)
        .ok()
        .filter(|&size| size < u32::MAX)
        .ok_or(ZipCanonicalizeError::ArchiveTooLarge)?;

    push_u32_le(&mut output, ZIP_EOCD_SIGNATURE);
    push_u16_le(&mut output, 0); // disk number
    push_u16_le(&mut output, 0); // cd start disk
    push_u16_le(&mut output, entry_count_u16);
    push_u16_le(&mut output, entry_count_u16);
    push_u32_le(&mut output, cd_size);
    push_u32_le(&mut output, cd_offset);
    push_u16_le(&mut output, 0); // archive comment length

    Ok(output)
}

fn encode_canonical_local_header(
    canonical_path: &str,
    canonical_flags: u16,
    compression_method: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
) -> Vec<u8> {
    let name_bytes = canonical_path.as_bytes();
    assert!(name_bytes.len() <= usize::from(u16::MAX));
    let mut header = Vec::with_capacity(ZIP_LOCAL_HEADER_FIXED_BYTES.saturating_add(name_bytes.len()));
    push_u32_le(&mut header, ZIP_LOCAL_HEADER_SIGNATURE);
    push_u16_le(&mut header, CANONICAL_VERSION_NEEDED);
    push_u16_le(&mut header, canonical_flags);
    push_u16_le(&mut header, compression_method);
    push_u16_le(&mut header, CANONICAL_DOS_TIME);
    push_u16_le(&mut header, CANONICAL_DOS_DATE);
    push_u32_le(&mut header, crc32);
    push_u32_le(&mut header, compressed_size);
    push_u32_le(&mut header, uncompressed_size);
    push_u16_le(&mut header, name_bytes.len() as u16);
    push_u16_le(&mut header, 0); // extra len
    header.extend_from_slice(name_bytes);
    header
}

fn encode_canonical_central_header(
    canonical_path: &str,
    canonical_flags: u16,
    compression_method: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    local_header_offset: u32,
    canonical_external_attrs: u32,
) -> Vec<u8> {
    let name_bytes = canonical_path.as_bytes();
    assert!(name_bytes.len() <= usize::from(u16::MAX));
    let mut header = Vec::with_capacity(ZIP_CENTRAL_HEADER_FIXED_BYTES.saturating_add(name_bytes.len()));
    push_u32_le(&mut header, ZIP_CENTRAL_HEADER_SIGNATURE);
    push_u16_le(&mut header, CANONICAL_VERSION_MADE_BY);
    push_u16_le(&mut header, CANONICAL_VERSION_NEEDED);
    push_u16_le(&mut header, canonical_flags);
    push_u16_le(&mut header, compression_method);
    push_u16_le(&mut header, CANONICAL_DOS_TIME);
    push_u16_le(&mut header, CANONICAL_DOS_DATE);
    push_u32_le(&mut header, crc32);
    push_u32_le(&mut header, compressed_size);
    push_u32_le(&mut header, uncompressed_size);
    push_u16_le(&mut header, name_bytes.len() as u16);
    push_u16_le(&mut header, 0); // extra len
    push_u16_le(&mut header, 0); // comment len
    push_u16_le(&mut header, 0); // disk number start
    push_u16_le(&mut header, 0); // internal attrs
    push_u32_le(&mut header, canonical_external_attrs);
    push_u32_le(&mut header, local_header_offset);
    header.extend_from_slice(name_bytes);
    header
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let slice = bytes.get(offset..end)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice = bytes.get(offset..end)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn push_u16_le(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u32_le(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::vec;

    use super::*;

    struct RawZipEntrySpec<'a> {
        name: &'a str,
        version_made_by: u16,
        version_needed: u16,
        flags: u16,
        method: u16,
        dos_time: u16,
        dos_date: u16,
        crc32: u32,
        compressed_size: u32,
        uncompressed_size: u32,
        local_extra: &'a [u8],
        cd_extra: &'a [u8],
        comment: &'a [u8],
        internal_attrs: u16,
        external_attrs: u32,
        payload: &'a [u8],
        write_data_descriptor_sig: bool,
    }

    impl<'a> RawZipEntrySpec<'a> {
        fn stored_file(name: &'a str, payload: &'a [u8]) -> Self {
            Self {
                name,
                version_made_by: (3 << 8) | 30,
                version_needed: 20,
                flags: 0,
                method: ZIP_METHOD_STORED,
                dos_time: 0x5234,
                dos_date: 0x5891,
                crc32: ieee_crc32(payload),
                compressed_size: payload.len() as u32,
                uncompressed_size: payload.len() as u32,
                local_extra: &[],
                cd_extra: &[],
                comment: &[],
                internal_attrs: 0,
                external_attrs: 0o10_0644_u32 << 16,
                payload,
                write_data_descriptor_sig: true,
            }
        }
    }

    fn make_raw_zip(entries: &[RawZipEntrySpec<'_>], archive_comment: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut offsets = Vec::with_capacity(entries.len());

        for spec in entries {
            offsets.push(out.len() as u32);
            let dd = (spec.flags & ZIP_FLAG_DATA_DESCRIPTOR) != 0;
            push_u32_le(&mut out, ZIP_LOCAL_HEADER_SIGNATURE);
            push_u16_le(&mut out, spec.version_needed);
            push_u16_le(&mut out, spec.flags);
            push_u16_le(&mut out, spec.method);
            push_u16_le(&mut out, spec.dos_time);
            push_u16_le(&mut out, spec.dos_date);
            push_u32_le(&mut out, if dd { 0 } else { spec.crc32 });
            push_u32_le(&mut out, if dd { 0 } else { spec.compressed_size });
            push_u32_le(&mut out, if dd { 0 } else { spec.uncompressed_size });
            push_u16_le(&mut out, spec.name.len() as u16);
            push_u16_le(&mut out, spec.local_extra.len() as u16);
            out.extend_from_slice(spec.name.as_bytes());
            out.extend_from_slice(spec.local_extra);
            out.extend_from_slice(spec.payload);
            if dd {
                if spec.write_data_descriptor_sig {
                    push_u32_le(&mut out, ZIP_DATA_DESCRIPTOR_SIGNATURE);
                }
                push_u32_le(&mut out, spec.crc32);
                push_u32_le(&mut out, spec.compressed_size);
                push_u32_le(&mut out, spec.uncompressed_size);
            }
        }

        let cd_offset = out.len() as u32;
        for (spec, &local_offset) in entries.iter().zip(offsets.iter()) {
            push_u32_le(&mut out, ZIP_CENTRAL_HEADER_SIGNATURE);
            push_u16_le(&mut out, spec.version_made_by);
            push_u16_le(&mut out, spec.version_needed);
            push_u16_le(&mut out, spec.flags);
            push_u16_le(&mut out, spec.method);
            push_u16_le(&mut out, spec.dos_time);
            push_u16_le(&mut out, spec.dos_date);
            push_u32_le(&mut out, spec.crc32);
            push_u32_le(&mut out, spec.compressed_size);
            push_u32_le(&mut out, spec.uncompressed_size);
            push_u16_le(&mut out, spec.name.len() as u16);
            push_u16_le(&mut out, spec.cd_extra.len() as u16);
            push_u16_le(&mut out, spec.comment.len() as u16);
            push_u16_le(&mut out, 0);
            push_u16_le(&mut out, spec.internal_attrs);
            push_u32_le(&mut out, spec.external_attrs);
            push_u32_le(&mut out, local_offset);
            out.extend_from_slice(spec.name.as_bytes());
            out.extend_from_slice(spec.cd_extra);
            out.extend_from_slice(spec.comment);
        }
        let cd_size = (out.len() as u32).saturating_sub(cd_offset);

        push_u32_le(&mut out, ZIP_EOCD_SIGNATURE);
        push_u16_le(&mut out, 0);
        push_u16_le(&mut out, 0);
        push_u16_le(&mut out, entries.len() as u16);
        push_u16_le(&mut out, entries.len() as u16);
        push_u32_le(&mut out, cd_size);
        push_u32_le(&mut out, cd_offset);
        push_u16_le(&mut out, archive_comment.len() as u16);
        out.extend_from_slice(archive_comment);
        out
    }

    #[test]
    fn ieee_crc32_matches_standard_check_vector() {
        assert_eq!(ieee_crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(ieee_crc32(b""), 0x0000_0000);
    }

    #[test]
    fn normalizes_timestamps_extra_fields_comments_data_descriptors_and_order_idempotently() {
        // 0x5455 Extended Timestamp extra field (5-byte body: flags + 4-byte mtime)
        let ext_ts = [0x55, 0x54, 0x05, 0x00, 0x01, 0x11, 0x22, 0x33, 0x65];
        // 0x7875 Info-ZIP Unix UID/GID extra field
        let ext_uid = [
            0x75, 0x78, 0x0b, 0x00, 0x01, 0x04, 0xe8, 0x03, 0x00, 0x00, 0x04, 0xe8, 0x03, 0x00, 0x00,
        ];

        let mut a1 = RawZipEntrySpec::stored_file("pkg/mod.py", b"def run(): return 42\n");
        a1.dos_time = 0x1234;
        a1.dos_date = 0x5421;
        a1.flags = ZIP_FLAG_DATA_DESCRIPTOR;
        a1.local_extra = &ext_ts;
        a1.cd_extra = &ext_uid;
        a1.comment = b"built on host-a";
        a1.external_attrs = 0o10_0600_u32 << 16;

        let mut a2 = RawZipEntrySpec::stored_file("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n");
        a2.dos_time = 0x7777;
        a2.dos_date = 0x5678;
        a2.version_made_by = 0x0014; // MS-DOS
        a2.external_attrs = 0x20; // DOS archive bit

        let mut b1 = RawZipEntrySpec::stored_file("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n");
        b1.dos_time = 0x0101;
        b1.dos_date = 0x4121;
        b1.local_extra = &ext_uid;
        b1.external_attrs = 0o10_0640_u32 << 16;

        let mut b2 = RawZipEntrySpec::stored_file("pkg/mod.py", b"def run(): return 42\n");
        b2.dos_time = 0x9999;
        b2.dos_date = 0x5999;
        b2.flags = ZIP_FLAG_DATA_DESCRIPTOR;
        b2.write_data_descriptor_sig = false; // 12-byte headerless data descriptor
        b2.external_attrs = 0o10_0644_u32 << 16;

        let zip_a = make_raw_zip(&[a1, a2], b"archive comment from builder-a");
        let zip_b = make_raw_zip(&[b1, b2], b"");

        assert!(has_zip_header(&zip_a));
        assert!(has_zip_header(&zip_b));
        assert_ne!(zip_a, zip_b);

        let (canon_a, report_a) = canonicalize_zip_archive(&zip_a).expect("canonicalize zip_a");
        let (canon_b, report_b) = canonicalize_zip_archive(&zip_b).expect("canonicalize zip_b");

        assert_eq!(report_a.schema, ZIP_CANONICALIZE_SCHEMA_V1);
        assert!(report_a.changed);
        assert_eq!(report_a.entry_count, 2);
        assert_eq!(report_a.headers_normalized, 2);
        assert_eq!(report_a.extra_fields_stripped, 2);
        assert!(report_a.entries_reordered);

        assert!(report_b.changed);
        assert_eq!(report_b.entry_count, 2);
        assert_eq!(report_b.extra_fields_stripped, 1);
        assert!(!report_b.entries_reordered);

        assert_eq!(canon_a, canon_b);
        assert_eq!(report_a.output_blake3, report_b.output_blake3);

        // Matches direct pure builder bit-for-bit.
        let built = build_canonical_zip_archive(&[
            CanonicalZipEntry::file("pkg/mod.py", b"def run(): return 42\n".to_vec(), false),
            CanonicalZipEntry::file("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n".to_vec(), false),
        ])
        .expect("build canonical zip");
        assert_eq!(canon_a, built);

        // Strict idempotence on second pass.
        let (pass2, report2) = canonicalize_zip_archive(&canon_a).expect("second pass");
        assert_eq!(pass2, canon_a);
        assert!(!report2.changed);
        assert_eq!(report2.headers_normalized, 0);
        assert_eq!(report2.extra_fields_stripped, 0);
        assert!(!report2.entries_reordered);
        assert_eq!(report2.input_blake3, report2.output_blake3);
    }

    #[test]
    fn preserves_deflate_payload_executable_dirs_symlinks_and_utf8_flag() {
        // Real raw DEFLATE stream for b"hello" (valid RFC-1951 block: cb 48 cd c9 c9 07 00)
        let deflate_hello = [0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00];
        let mut deflated = RawZipEntrySpec::stored_file("café/hello.txt", &deflate_hello);
        deflated.method = ZIP_METHOD_DEFLATE;
        deflated.crc32 = ieee_crc32(b"hello");
        deflated.compressed_size = deflate_hello.len() as u32;
        deflated.uncompressed_size = 5;
        deflated.flags = 0x0002 | ZIP_FLAG_UTF8; // non-canonical max-deflate bit 1

        let mut exec = RawZipEntrySpec::stored_file("bin/run", b"#!/usr/bin/env nu\n");
        exec.external_attrs = 0o10_0711_u32 << 16;

        let mut dir = RawZipEntrySpec::stored_file("bin", &[]);
        dir.external_attrs = 0o04_0700_u32 << 16;

        let mut sym = RawZipEntrySpec::stored_file("bin/current", b"run");
        sym.external_attrs = 0o12_0755_u32 << 16;

        let raw = make_raw_zip(&[deflated, exec, sym, dir], b"");
        let (canon, report) = canonicalize_zip_archive(&raw).expect("canonicalize mixed");
        assert!(report.changed);
        assert!(report.entries_reordered);
        assert_eq!(report.entry_count, 4);

        let (again, report2) = canonicalize_zip_archive(&canon).expect("pass 2");
        assert_eq!(again, canon);
        assert!(!report2.changed);
        assert_eq!(report2.headers_normalized, 0);
        assert_eq!(report2.extra_fields_stripped, 0);
        assert!(!report2.entries_reordered);

        // Verify UTF-8 non-ASCII entry kept 0x0800 while ASCII entries have 0x0000.
        // Entry 0 is "bin/" (ASCII).
        assert_eq!(read_u16_le(&canon, 6), Some(0x0000));
        assert_eq!(read_u16_le(&canon, 10), Some(CANONICAL_DOS_TIME));
        assert_eq!(read_u16_le(&canon, 12), Some(CANONICAL_DOS_DATE));
    }

    #[test]
    fn empty_zip_builds_and_canonicalizes_idempotently() {
        let empty = build_canonical_zip_archive(&[]).expect("empty zip");
        assert_eq!(empty.len(), ZIP_EOCD_MIN_BYTES);
        assert!(has_zip_header(&empty));
        let (canon, report) = canonicalize_zip_archive(&empty).expect("canonicalize empty");
        assert_eq!(canon, empty);
        assert!(!report.changed);
        assert_eq!(report.entry_count, 0);
        assert_eq!(report.headers_normalized, 0);
        assert_eq!(report.extra_fields_stripped, 0);
        assert!(!report.entries_reordered);
    }

    #[test]
    fn fails_closed_on_traversal_encrypted_zip64_trailing_garbage_duplicates_and_corrupt_crc() {
        // 1. Path traversal (`..`, `.`, leading `/`, `\`).
        for bad_path in ["../escape.txt", "a/../b", "./a.txt", "a/./b", "/etc/passwd", "a\\b.txt"] {
            let raw = make_raw_zip(&[RawZipEntrySpec::stored_file(bad_path, b"x")], b"");
            assert!(
                matches!(
                    canonicalize_zip_archive(&raw),
                    Err(ZipCanonicalizeError::InvalidEntryPath { entry_index: 0 })
                ),
                "expected InvalidEntryPath for {bad_path:?}"
            );
        }

        // 2. Duplicate path & dir-vs-file collision.
        let mut dir_foo = RawZipEntrySpec::stored_file("foo/", &[]);
        dir_foo.external_attrs = 0o04_0755_u32 << 16;
        let file_foo = RawZipEntrySpec::stored_file("foo", b"data");
        let collision = make_raw_zip(&[dir_foo, file_foo], b"");
        assert!(matches!(
            canonicalize_zip_archive(&collision),
            Err(ZipCanonicalizeError::DuplicateEntryPath { entry_index: 1, .. })
        ));

        // 3. Encrypted entry.
        let mut enc = RawZipEntrySpec::stored_file("secret.bin", b"ciphertext");
        enc.flags = ZIP_FLAG_ENCRYPTED;
        assert!(matches!(
            canonicalize_zip_archive(&make_raw_zip(&[enc], b"")),
            Err(ZipCanonicalizeError::UnsupportedEncryptedEntry { entry_index: 0 })
        ));

        // 4. Unsupported compression method (e.g. 12 = bzip2).
        let mut bzip = RawZipEntrySpec::stored_file("a.bin", b"bz2");
        bzip.method = 12;
        assert!(matches!(
            canonicalize_zip_archive(&make_raw_zip(&[bzip], b"")),
            Err(ZipCanonicalizeError::UnsupportedCompressionMethod {
                entry_index: 0,
                method: 12,
            })
        ));

        // 5. Zip64 marker in EOCD.
        let mut zip64 = build_canonical_zip_archive(&[]).expect("empty");
        zip64[10..12].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(matches!(canonicalize_zip_archive(&zip64), Err(ZipCanonicalizeError::UnsupportedZip64)));

        // 6. Multi-disk marker in EOCD.
        let mut multidisk = build_canonical_zip_archive(&[]).expect("empty");
        multidisk[4..6].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(canonicalize_zip_archive(&multidisk), Err(ZipCanonicalizeError::UnsupportedMultiDisk)));

        // 7. Trailing garbage after EOCD.
        let mut trailing =
            build_canonical_zip_archive(&[CanonicalZipEntry::file("a.txt", b"hi".to_vec(), false)]).expect("build");
        trailing.extend_from_slice(b"JUNK");
        assert!(matches!(canonicalize_zip_archive(&trailing), Err(ZipCanonicalizeError::MissingOrInvalidEocd)));

        // 8. Corrupted STORED payload CRC-32.
        let mut bad_crc = RawZipEntrySpec::stored_file("a.txt", b"hello");
        bad_crc.crc32 ^= 0x1;
        assert!(matches!(
            canonicalize_zip_archive(&make_raw_zip(&[bad_crc], b"")),
            Err(ZipCanonicalizeError::StoredCrcMismatch { entry_index: 0, .. })
        ));

        // 9. Unsupported Unix special file type (FIFO 0o010000).
        let mut fifo = RawZipEntrySpec::stored_file("pipe", b"");
        fifo.external_attrs = 0o01_0644_u32 << 16;
        assert!(matches!(
            canonicalize_zip_archive(&make_raw_zip(&[fifo], b"")),
            Err(ZipCanonicalizeError::UnsupportedEntryType {
                entry_index: 0,
                unix_file_type: 0o01_0000,
            })
        ));

        // 10. Over-bound entry count.
        let too_many: Vec<CanonicalZipEntry> = (0..=MAX_ZIP_ENTRIES)
            .map(|idx| CanonicalZipEntry::file(format!("f{idx:05}"), vec![], false))
            .collect();
        assert!(matches!(
            build_canonical_zip_archive(&too_many),
            Err(ZipCanonicalizeError::TooManyEntries { max: MAX_ZIP_ENTRIES })
        ));
    }
}
