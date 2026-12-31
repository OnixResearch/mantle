//! Pure `#![no_std]` + `alloc` wire format, bounds validation, and static-HTTP
//! closure planner for `delta.v1` `zstd --patch-from` blob deltas and
//! `manifest.v2` base-relative closure updates.
//!
//! Performs zero filesystem, environment, clock, process, or network I/O.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use crate::early_cutoff::format_delta_digest_hex;
use crate::model::DeltaDigest;

/// Frozen magic bytes for `delta.v1` blob delta headers.
pub const ZSTD_PATCH_DELTA_MAGIC: [u8; 8] = *b"MNTLDLT1";

/// Frozen wire format version for `delta.v1` blob deltas.
pub const ZSTD_PATCH_FORMAT_VERSION: u8 = 1;

/// Default maximum permitted base blob size in bytes (64 MiB).
pub const DEFAULT_MAX_BASE_BLOB_BYTES: u64 = 64 * 1024 * 1024;

/// Default maximum permitted target blob size in bytes (64 MiB).
pub const DEFAULT_MAX_TARGET_BLOB_BYTES: u64 = 64 * 1024 * 1024;

/// Default maximum permitted compressed delta payload size in bytes (64 MiB).
pub const DEFAULT_MAX_DELTA_PAYLOAD_BYTES: u64 = 64 * 1024 * 1024;

/// Fixed serialized byte length of [`ZstdPatchDeltaHeader`].
///
/// Layout (little-endian):
/// - `magic`: `[u8; 8]` (0..8)
/// - `version`: `u8` (8..9)
/// - `compression_level`: `i32` (9..13)
/// - `base_digest`: `[u8; 32]` (13..45)
/// - `target_digest`: `[u8; 32]` (45..77)
/// - `base_size`: `u64` (77..85)
/// - `target_size`: `u64` (85..93)
/// - `payload_len`: `u64` (93..101)
/// - `payload_blake3`: `[u8; 32]` (101..133)
pub const ZSTD_PATCH_HEADER_BYTES: usize = 8 + 1 + 4 + 32 + 32 + 8 + 8 + 8 + 32;

/// Minimum permitted zstd compression level for `delta.v1` blobs.
pub const MIN_ZSTD_COMPRESSION_LEVEL: i32 = -7;

/// Maximum permitted zstd compression level for `delta.v1` blobs.
pub const MAX_ZSTD_COMPRESSION_LEVEL: i32 = 22;

/// Default zstd compression level for `delta.v1` patch encoding.
pub const DEFAULT_ZSTD_COMPRESSION_LEVEL: i32 = 9;

/// Minimum valid zstd window log (`2^10 = 1 KiB`).
pub const MIN_ZSTD_WINDOW_LOG: u32 = 10;

/// Default maximum zstd window log (`2^28 = 256 MiB`, covering 64 MiB base +
/// 64 MiB target plus zstd block margin).
pub const DEFAULT_MAX_ZSTD_WINDOW_LOG: u32 = 28;

/// Hard upper ceiling for zstd window log accepted by this module (`2^30 = 1 GiB`).
pub const HARD_MAX_ZSTD_WINDOW_LOG: u32 = 30;

/// Canonical schema identifier for `manifest.v2` base-relative static-HTTP
/// closure manifests.
pub const BASE_RELATIVE_MANIFEST_V2_SCHEMA: &str = "mantle.static-http.manifest.v2";

/// Default maximum gap in bytes bridged when coalescing adjacent HTTP range
/// requests against the same pack file (64 KiB).
pub const DEFAULT_MAX_COALESCED_GAP_BYTES: u64 = 64 * 1024;

/// Default maximum coalesced HTTP range request length in bytes (16 MiB).
pub const DEFAULT_MAX_COALESCED_RANGE_BYTES: u64 = 16 * 1024 * 1024;

/// Default maximum number of changed blobs permitted in a single
/// [`BaseRelativeManifestV2`].
pub const DEFAULT_MAX_MANIFEST_BLOBS: usize = 65_536;

/// Default maximum number of elided unchanged paths permitted in a single
/// [`BaseRelativeManifestV2`].
pub const DEFAULT_MAX_ELIDED_PATHS: usize = 65_536;

/// Default maximum number of coalesced HTTP byte-range requests in one plan.
pub const DEFAULT_MAX_HTTP_RANGES: usize = 16_384;

/// Maximum permitted relative path length in bytes.
pub const MAX_RELATIVE_PATH_BYTES: usize = 1_024;

const BASIS_POINTS_SCALE: u128 = 10_000;

const _: () = assert!(ZSTD_PATCH_HEADER_BYTES == 133);
const _: () = assert!(MIN_ZSTD_WINDOW_LOG <= DEFAULT_MAX_ZSTD_WINDOW_LOG);
const _: () = assert!(DEFAULT_MAX_ZSTD_WINDOW_LOG <= HARD_MAX_ZSTD_WINDOW_LOG);
const _: () = assert!(DEFAULT_ZSTD_COMPRESSION_LEVEL >= MIN_ZSTD_COMPRESSION_LEVEL);
const _: () = assert!(DEFAULT_ZSTD_COMPRESSION_LEVEL <= MAX_ZSTD_COMPRESSION_LEVEL);

/// Fail-closed error type for `delta.v1` header/wire validation and
/// `manifest.v2` static-HTTP fetch planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZstdPatchCoreError {
    InvalidHeaderLength {
        expected: usize,
        actual: usize,
    },
    TruncatedDeltaBlob {
        expected_total: u64,
        actual: usize,
    },
    TrailingDeltaBytes {
        expected_total: u64,
        actual: usize,
    },
    InvalidMagic {
        actual: [u8; 8],
    },
    UnsupportedVersion {
        expected: u8,
        actual: u8,
    },
    InvalidCompressionLevel {
        level: i32,
        min: i32,
        max: i32,
    },
    EmptyPayload,
    BaseSizeExceedsLimit {
        size: u64,
        max: u64,
    },
    TargetSizeExceedsLimit {
        size: u64,
        max: u64,
    },
    PayloadSizeExceedsLimit {
        size: u64,
        max: u64,
    },
    PayloadDigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    InvalidWindowLogLimit {
        max_window_log: u32,
    },
    ArithmeticOverflow {
        context: &'static str,
    },
    InvalidManifestSchema {
        expected: &'static str,
        actual: String,
    },
    InvalidRelativePath {
        field: &'static str,
        path: String,
    },
    DuplicateBlobPath {
        path: String,
    },
    PathBothElidedAndChanged {
        path: String,
    },
    TooManyManifestBlobs {
        count: usize,
        max: usize,
    },
    TooManyElidedPaths {
        count: usize,
        max: usize,
    },
    TooManyHttpRanges {
        count: usize,
        max: usize,
    },
    InvalidByteRange {
        pack_rel_path: String,
        byte_offset: u64,
        byte_len: u64,
    },
    PatchStrategyMismatch {
        path: String,
        detail: &'static str,
    },
    InvalidFetchPlanLimits {
        detail: &'static str,
    },
}

impl fmt::Display for ZstdPatchCoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHeaderLength { expected, actual } => {
                write!(f, "invalid delta header length: expected {expected} bytes, got {actual}")
            }
            Self::TruncatedDeltaBlob { expected_total, actual } => {
                write!(f, "truncated delta blob: expected {expected_total} bytes, got {actual}")
            }
            Self::TrailingDeltaBytes { expected_total, actual } => {
                write!(f, "trailing bytes in delta blob: expected {expected_total} bytes, got {actual}")
            }
            Self::InvalidMagic { actual } => {
                write!(f, "invalid delta magic bytes: {actual:?}")
            }
            Self::UnsupportedVersion { expected, actual } => {
                write!(f, "unsupported delta format version: expected {expected}, got {actual}")
            }
            Self::InvalidCompressionLevel { level, min, max } => {
                write!(f, "invalid zstd compression level {level}: expected {min}..={max}")
            }
            Self::EmptyPayload => write!(f, "delta payload must not be empty"),
            Self::BaseSizeExceedsLimit { size, max } => {
                write!(f, "base blob size {size} exceeds limit {max}")
            }
            Self::TargetSizeExceedsLimit { size, max } => {
                write!(f, "target blob size {size} exceeds limit {max}")
            }
            Self::PayloadSizeExceedsLimit { size, max } => {
                write!(f, "delta payload size {size} exceeds limit {max}")
            }
            Self::PayloadDigestMismatch { .. } => {
                write!(f, "delta payload BLAKE3 digest mismatch")
            }
            Self::InvalidWindowLogLimit { max_window_log } => {
                write!(
                    f,
                    "invalid max_window_log {max_window_log}: expected {MIN_ZSTD_WINDOW_LOG}..={HARD_MAX_ZSTD_WINDOW_LOG}"
                )
            }
            Self::ArithmeticOverflow { context } => {
                write!(f, "arithmetic overflow while computing {context}")
            }
            Self::InvalidManifestSchema { expected, actual } => {
                write!(f, "invalid manifest schema: expected '{expected}', got '{actual}'")
            }
            Self::InvalidRelativePath { field, path } => {
                write!(f, "invalid relative path for {field}: '{path}'")
            }
            Self::DuplicateBlobPath { path } => {
                write!(f, "duplicate changed blob path in manifest: '{path}'")
            }
            Self::PathBothElidedAndChanged { path } => {
                write!(f, "path appears in both elided_unchanged_paths and changed_blobs: '{path}'")
            }
            Self::TooManyManifestBlobs { count, max } => {
                write!(f, "manifest changed_blobs count {count} exceeds limit {max}")
            }
            Self::TooManyElidedPaths { count, max } => {
                write!(f, "manifest elided_unchanged_paths count {count} exceeds limit {max}")
            }
            Self::TooManyHttpRanges { count, max } => {
                write!(f, "planned HTTP byte-range request count {count} exceeds limit {max}")
            }
            Self::InvalidByteRange {
                pack_rel_path,
                byte_offset,
                byte_len,
            } => {
                write!(f, "invalid byte range on '{pack_rel_path}': offset={byte_offset}, len={byte_len}")
            }
            Self::PatchStrategyMismatch { path, detail } => {
                write!(f, "invalid zstd patch strategy for '{path}': {detail}")
            }
            Self::InvalidFetchPlanLimits { detail } => {
                write!(f, "invalid static-HTTP fetch plan limits: {detail}")
            }
        }
    }
}

impl Error for ZstdPatchCoreError {}

/// Bounds enforced when encoding, decoding, or validating `delta.v1` blob
/// deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZstdPatchLimits {
    pub max_base_blob_bytes: u64,
    pub max_target_blob_bytes: u64,
    pub max_delta_payload_bytes: u64,
    pub max_window_log: u32,
}

impl Default for ZstdPatchLimits {
    fn default() -> Self {
        Self {
            max_base_blob_bytes: DEFAULT_MAX_BASE_BLOB_BYTES,
            max_target_blob_bytes: DEFAULT_MAX_TARGET_BLOB_BYTES,
            max_delta_payload_bytes: DEFAULT_MAX_DELTA_PAYLOAD_BYTES,
            max_window_log: DEFAULT_MAX_ZSTD_WINDOW_LOG,
        }
    }
}

impl ZstdPatchLimits {
    /// Validate that the configured limits are internally consistent.
    pub fn validate(&self) -> Result<(), ZstdPatchCoreError> {
        if !(MIN_ZSTD_WINDOW_LOG..=HARD_MAX_ZSTD_WINDOW_LOG).contains(&self.max_window_log) {
            return Err(ZstdPatchCoreError::InvalidWindowLogLimit {
                max_window_log: self.max_window_log,
            });
        }
        Ok(())
    }
}

/// Frozen `delta.v1` header prefixing every static-HTTP `zstd --patch-from`
/// blob delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZstdPatchDeltaHeader {
    pub magic: [u8; 8],
    pub version: u8,
    pub compression_level: i32,
    pub base_digest: [u8; 32],
    pub target_digest: [u8; 32],
    pub base_size: u64,
    pub target_size: u64,
    pub payload_len: u64,
    pub payload_blake3: [u8; 32],
}

impl ZstdPatchDeltaHeader {
    /// Construct a new `delta.v1` header with frozen magic and version bytes.
    pub fn new(
        compression_level: i32,
        base_digest: [u8; 32],
        target_digest: [u8; 32],
        base_size: u64,
        target_size: u64,
        payload_len: u64,
        payload_blake3: [u8; 32],
    ) -> Result<Self, ZstdPatchCoreError> {
        let header = Self {
            magic: ZSTD_PATCH_DELTA_MAGIC,
            version: ZSTD_PATCH_FORMAT_VERSION,
            compression_level,
            base_digest,
            target_digest,
            base_size,
            target_size,
            payload_len,
            payload_blake3,
        };
        header.validate_invariants()?;
        Ok(header)
    }

    /// Validate magic, version, compression level, non-empty payload, and
    /// header + payload wire length overflow invariants.
    fn validate_invariants(&self) -> Result<(), ZstdPatchCoreError> {
        if self.magic != ZSTD_PATCH_DELTA_MAGIC {
            return Err(ZstdPatchCoreError::InvalidMagic { actual: self.magic });
        }
        if self.version != ZSTD_PATCH_FORMAT_VERSION {
            return Err(ZstdPatchCoreError::UnsupportedVersion {
                expected: ZSTD_PATCH_FORMAT_VERSION,
                actual: self.version,
            });
        }
        if !(MIN_ZSTD_COMPRESSION_LEVEL..=MAX_ZSTD_COMPRESSION_LEVEL).contains(&self.compression_level) {
            return Err(ZstdPatchCoreError::InvalidCompressionLevel {
                level: self.compression_level,
                min: MIN_ZSTD_COMPRESSION_LEVEL,
                max: MAX_ZSTD_COMPRESSION_LEVEL,
            });
        }
        if self.payload_len == 0 {
            return Err(ZstdPatchCoreError::EmptyPayload);
        }
        let _ = self.total_wire_bytes()?;
        Ok(())
    }

    /// Validate header invariants and size bounds against `limits`.
    pub fn validate(&self, limits: &ZstdPatchLimits) -> Result<(), ZstdPatchCoreError> {
        limits.validate()?;
        self.validate_invariants()?;
        if self.base_size > limits.max_base_blob_bytes {
            return Err(ZstdPatchCoreError::BaseSizeExceedsLimit {
                size: self.base_size,
                max: limits.max_base_blob_bytes,
            });
        }
        if self.target_size > limits.max_target_blob_bytes {
            return Err(ZstdPatchCoreError::TargetSizeExceedsLimit {
                size: self.target_size,
                max: limits.max_target_blob_bytes,
            });
        }
        if self.payload_len > limits.max_delta_payload_bytes {
            return Err(ZstdPatchCoreError::PayloadSizeExceedsLimit {
                size: self.payload_len,
                max: limits.max_delta_payload_bytes,
            });
        }
        Ok(())
    }

    /// Total serialized delta blob length in bytes (`ZSTD_PATCH_HEADER_BYTES + payload_len`).
    pub fn total_wire_bytes(&self) -> Result<u64, ZstdPatchCoreError> {
        (ZSTD_PATCH_HEADER_BYTES as u64)
            .checked_add(self.payload_len)
            .ok_or(ZstdPatchCoreError::ArithmeticOverflow {
                context: "delta total_wire_bytes",
            })
    }

    /// Deterministic little-endian binary encoding of the header.
    pub fn to_bytes(&self) -> [u8; ZSTD_PATCH_HEADER_BYTES] {
        let mut out = [0_u8; ZSTD_PATCH_HEADER_BYTES];
        out[0..8].copy_from_slice(&self.magic);
        out[8] = self.version;
        out[9..13].copy_from_slice(&self.compression_level.to_le_bytes());
        out[13..45].copy_from_slice(&self.base_digest);
        out[45..77].copy_from_slice(&self.target_digest);
        out[77..85].copy_from_slice(&self.base_size.to_le_bytes());
        out[85..93].copy_from_slice(&self.target_size.to_le_bytes());
        out[93..101].copy_from_slice(&self.payload_len.to_le_bytes());
        out[101..133].copy_from_slice(&self.payload_blake3);
        out
    }

    /// Deterministic binary decoding with strict length, magic, version,
    /// compression level, and limit validation.
    pub fn from_bytes(bytes: &[u8], limits: &ZstdPatchLimits) -> Result<Self, ZstdPatchCoreError> {
        if bytes.len() != ZSTD_PATCH_HEADER_BYTES {
            return Err(ZstdPatchCoreError::InvalidHeaderLength {
                expected: ZSTD_PATCH_HEADER_BYTES,
                actual: bytes.len(),
            });
        }
        let mut magic = [0_u8; 8];
        magic.copy_from_slice(&bytes[0..8]);
        let version = bytes[8];
        let mut level_bytes = [0_u8; 4];
        level_bytes.copy_from_slice(&bytes[9..13]);
        let compression_level = i32::from_le_bytes(level_bytes);

        let mut base_digest = [0_u8; 32];
        base_digest.copy_from_slice(&bytes[13..45]);
        let mut target_digest = [0_u8; 32];
        target_digest.copy_from_slice(&bytes[45..77]);

        let mut base_size_bytes = [0_u8; 8];
        base_size_bytes.copy_from_slice(&bytes[77..85]);
        let base_size = u64::from_le_bytes(base_size_bytes);

        let mut target_size_bytes = [0_u8; 8];
        target_size_bytes.copy_from_slice(&bytes[85..93]);
        let target_size = u64::from_le_bytes(target_size_bytes);

        let mut payload_len_bytes = [0_u8; 8];
        payload_len_bytes.copy_from_slice(&bytes[93..101]);
        let payload_len = u64::from_le_bytes(payload_len_bytes);

        let mut payload_blake3 = [0_u8; 32];
        payload_blake3.copy_from_slice(&bytes[101..133]);

        let header = Self {
            magic,
            version,
            compression_level,
            base_digest,
            target_digest,
            base_size,
            target_size,
            payload_len,
            payload_blake3,
        };
        header.validate(limits)?;
        Ok(header)
    }

    /// Parse a full `delta.v1` wire blob (`header || compressed_payload`) and
    /// verify exact length (rejecting truncated or trailing bytes).
    pub fn parse_delta_blob<'a>(
        blob: &'a [u8],
        limits: &ZstdPatchLimits,
    ) -> Result<(Self, &'a [u8]), ZstdPatchCoreError> {
        if blob.len() < ZSTD_PATCH_HEADER_BYTES {
            return Err(ZstdPatchCoreError::TruncatedDeltaBlob {
                expected_total: ZSTD_PATCH_HEADER_BYTES as u64,
                actual: blob.len(),
            });
        }
        let header = Self::from_bytes(&blob[..ZSTD_PATCH_HEADER_BYTES], limits)?;
        let expected_total = header.total_wire_bytes()?;
        let actual_u64 = blob.len() as u64;
        if actual_u64 < expected_total {
            return Err(ZstdPatchCoreError::TruncatedDeltaBlob {
                expected_total,
                actual: blob.len(),
            });
        }
        if actual_u64 > expected_total {
            return Err(ZstdPatchCoreError::TrailingDeltaBytes {
                expected_total,
                actual: blob.len(),
            });
        }
        Ok((header, &blob[ZSTD_PATCH_HEADER_BYTES..]))
    }
}

/// Compute a 32-byte BLAKE3 digest in `no_std`.
pub fn blake3_digest(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// Verify that `payload` matches `header.payload_len` and `header.payload_blake3`.
pub fn verify_delta_payload_digest(header: &ZstdPatchDeltaHeader, payload: &[u8]) -> Result<(), ZstdPatchCoreError> {
    let expected_total = header.total_wire_bytes()?;
    let actual_payload_len = payload.len() as u64;
    if actual_payload_len < header.payload_len {
        return Err(ZstdPatchCoreError::TruncatedDeltaBlob {
            expected_total,
            actual: ZSTD_PATCH_HEADER_BYTES.saturating_add(payload.len()),
        });
    }
    if actual_payload_len > header.payload_len {
        return Err(ZstdPatchCoreError::TrailingDeltaBytes {
            expected_total,
            actual: ZSTD_PATCH_HEADER_BYTES.saturating_add(payload.len()),
        });
    }
    let actual = blake3_digest(payload);
    if actual != header.payload_blake3 {
        return Err(ZstdPatchCoreError::PayloadDigestMismatch {
            expected: header.payload_blake3,
            actual,
        });
    }
    Ok(())
}

/// Compute the zstd `WindowLog` sized to cover `base_len + target_len` plus a
/// one-block margin (`min(base_len, 128 KiB)`) so trailing blocks never evict
/// the start of the `ref_prefix` dictionary, clamped safely to
/// `[MIN_ZSTD_WINDOW_LOG, max_window_log]`.
pub fn compute_patch_window_log(
    base_len: u64,
    target_len: u64,
    max_window_log: u32,
) -> Result<u32, ZstdPatchCoreError> {
    if !(MIN_ZSTD_WINDOW_LOG..=HARD_MAX_ZSTD_WINDOW_LOG).contains(&max_window_log) {
        return Err(ZstdPatchCoreError::InvalidWindowLogLimit { max_window_log });
    }
    const ZSTD_BLOCK_MARGIN_BYTES: u64 = 128 * 1024;
    let margin = base_len.min(ZSTD_BLOCK_MARGIN_BYTES);
    let combined = base_len.saturating_add(target_len).saturating_add(margin);
    if combined <= (1_u64 << MIN_ZSTD_WINDOW_LOG) {
        return Ok(MIN_ZSTD_WINDOW_LOG);
    }
    let ceil_log2 = u64::BITS - (combined - 1).leading_zeros();
    Ok(ceil_log2.clamp(MIN_ZSTD_WINDOW_LOG, max_window_log))
}

/// Explicit fallback source attached to a changed blob when a `ZstdPatchRange`
/// cannot be applied (missing local base or runtime verification failure).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticHttpFallbackSource {
    ChunkPackRange {
        pack_rel_path: String,
        byte_offset: u64,
        byte_len: u64,
    },
    FullNar {
        nar_rel_path: String,
        nar_size: u64,
    },
}

/// Per-blob retrieval strategy in a [`BaseRelativeManifestV2`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticHttpBlobStrategy {
    ZstdPatchRange {
        pack_rel_path: String,
        byte_offset: u64,
        byte_len: u64,
        delta_header: ZstdPatchDeltaHeader,
    },
    ChunkPackRange {
        pack_rel_path: String,
        byte_offset: u64,
        byte_len: u64,
    },
    FullNarFallback {
        nar_rel_path: String,
        nar_size: u64,
    },
}

/// Single changed blob entry in a [`BaseRelativeManifestV2`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseRelativeBlobEntry {
    pub path: String,
    pub base_digest: Option<[u8; 32]>,
    pub target_digest: [u8; 32],
    pub target_size: u64,
    pub strategy: StaticHttpBlobStrategy,
    pub fallback: Option<StaticHttpFallbackSource>,
}

/// Base-relative closure manifest (`manifest.v2`) for static-HTTP delta updates.
///
/// Unchanged paths/subtrees carried verbatim from `base_manifest_digest` are
/// listed once in `elided_unchanged_paths` without re-enumerating their subtrees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseRelativeManifestV2 {
    pub schema: String,
    pub base_manifest_digest: [u8; 32],
    pub target_manifest_digest: [u8; 32],
    pub elided_unchanged_paths: BTreeSet<String>,
    pub changed_blobs: Vec<BaseRelativeBlobEntry>,
}

impl BaseRelativeManifestV2 {
    /// Construct a new `manifest.v2` with the canonical schema string.
    pub fn new(
        base_manifest_digest: [u8; 32],
        target_manifest_digest: [u8; 32],
        elided_unchanged_paths: BTreeSet<String>,
        changed_blobs: Vec<BaseRelativeBlobEntry>,
    ) -> Self {
        Self {
            schema: BASE_RELATIVE_MANIFEST_V2_SCHEMA.to_string(),
            base_manifest_digest,
            target_manifest_digest,
            elided_unchanged_paths,
            changed_blobs,
        }
    }

    /// Validate schema, relative paths, uniqueness, header consistency, and
    /// configured limits.
    pub fn validate(&self, limits: &StaticHttpFetchLimits) -> Result<(), ZstdPatchCoreError> {
        limits.validate()?;
        if self.schema != BASE_RELATIVE_MANIFEST_V2_SCHEMA {
            return Err(ZstdPatchCoreError::InvalidManifestSchema {
                expected: BASE_RELATIVE_MANIFEST_V2_SCHEMA,
                actual: self.schema.clone(),
            });
        }
        if self.elided_unchanged_paths.len() > limits.max_elided_paths {
            return Err(ZstdPatchCoreError::TooManyElidedPaths {
                count: self.elided_unchanged_paths.len(),
                max: limits.max_elided_paths,
            });
        }
        if self.changed_blobs.len() > limits.max_manifest_blobs {
            return Err(ZstdPatchCoreError::TooManyManifestBlobs {
                count: self.changed_blobs.len(),
                max: limits.max_manifest_blobs,
            });
        }
        for elided in &self.elided_unchanged_paths {
            validate_relative_path("elided_unchanged_paths", elided)?;
        }

        let mut seen_paths = BTreeSet::new();
        for entry in &self.changed_blobs {
            validate_relative_path("changed_blobs.path", &entry.path)?;
            if !seen_paths.insert(entry.path.as_str()) {
                return Err(ZstdPatchCoreError::DuplicateBlobPath {
                    path: entry.path.clone(),
                });
            }
            if self.elided_unchanged_paths.contains(&entry.path) {
                return Err(ZstdPatchCoreError::PathBothElidedAndChanged {
                    path: entry.path.clone(),
                });
            }
            if entry.target_size > limits.patch_limits.max_target_blob_bytes {
                return Err(ZstdPatchCoreError::TargetSizeExceedsLimit {
                    size: entry.target_size,
                    max: limits.patch_limits.max_target_blob_bytes,
                });
            }
            validate_blob_strategy(entry, &limits.patch_limits)?;
            if let Some(fallback) = &entry.fallback {
                validate_fallback_source(fallback)?;
            }
        }
        Ok(())
    }
}

/// Bounds and range-coalescing controls for [`plan_static_http_fetch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticHttpFetchLimits {
    pub patch_limits: ZstdPatchLimits,
    pub max_coalesced_gap_bytes: u64,
    pub max_coalesced_range_bytes: u64,
    pub max_manifest_blobs: usize,
    pub max_elided_paths: usize,
    pub max_http_ranges: usize,
}

impl Default for StaticHttpFetchLimits {
    fn default() -> Self {
        Self {
            patch_limits: ZstdPatchLimits::default(),
            max_coalesced_gap_bytes: DEFAULT_MAX_COALESCED_GAP_BYTES,
            max_coalesced_range_bytes: DEFAULT_MAX_COALESCED_RANGE_BYTES,
            max_manifest_blobs: DEFAULT_MAX_MANIFEST_BLOBS,
            max_elided_paths: DEFAULT_MAX_ELIDED_PATHS,
            max_http_ranges: DEFAULT_MAX_HTTP_RANGES,
        }
    }
}

impl StaticHttpFetchLimits {
    /// Validate fetch planning limits.
    pub fn validate(&self) -> Result<(), ZstdPatchCoreError> {
        self.patch_limits.validate()?;
        if self.max_coalesced_range_bytes == 0 {
            return Err(ZstdPatchCoreError::InvalidFetchPlanLimits {
                detail: "max_coalesced_range_bytes must be non-zero",
            });
        }
        if self.max_http_ranges == 0 {
            return Err(ZstdPatchCoreError::InvalidFetchPlanLimits {
                detail: "max_http_ranges must be non-zero",
            });
        }
        Ok(())
    }
}

/// Kind of payload carried by a planned byte-range slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlannedRangeKind {
    ZstdPatch,
    ChunkPack,
    FallbackChunkPack,
}

/// Individual blob slice mapped inside a [`CoalescedHttpRangeRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRangeSlice {
    pub blob_path: String,
    pub target_digest: [u8; 32],
    pub pack_byte_offset: u64,
    pub relative_offset_in_range: u64,
    pub byte_len: u64,
    pub kind: PlannedRangeKind,
}

/// Single HTTP `Range: bytes=start-end` request targeting one static pack file,
/// potentially coalescing multiple adjacent/nearby blob slices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoalescedHttpRangeRequest {
    pub pack_rel_path: String,
    pub byte_offset: u64,
    pub byte_len: u64,
    pub gap_overhead_bytes: u64,
    pub slices: Vec<PlannedRangeSlice>,
}

impl CoalescedHttpRangeRequest {
    /// Inclusive end byte offset (`byte_offset + byte_len - 1`).
    pub fn inclusive_end_byte(&self) -> u64 {
        self.byte_offset.saturating_add(self.byte_len.saturating_sub(1))
    }

    /// Format the HTTP `Range` header value (`bytes=<start>-<end>`).
    pub fn http_range_header_value(&self) -> String {
        format!("bytes={}-{}", self.byte_offset, self.inclusive_end_byte())
    }
}

/// Direct full-NAR static-HTTP request scheduled when no delta/chunk range is
/// usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullNarHttpRequest {
    pub blob_path: String,
    pub target_digest: [u8; 32],
    pub nar_rel_path: String,
    pub nar_size: u64,
}

/// Reason a fallback path is recorded in [`StaticHttpFetchPlan::expected_fallbacks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlannedFallbackReason {
    /// Local store does not contain the base blob required by `ZstdPatchRange`.
    MissingLocalBase { required_base_digest: [u8; 32] },
    /// Patch range is scheduled, and this fallback path will be used if runtime
    /// verification fails.
    OnPatchVerificationFailure,
    /// Manifest explicitly specified `FullNarFallback`.
    ManifestRequestedFullNar,
}

/// Deterministic fallback target recorded for a changed blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedFallbackPath {
    pub blob_path: String,
    pub target_digest: [u8; 32],
    pub reason: PlannedFallbackReason,
    pub fallback_rel_path: String,
    pub fallback_byte_range: Option<(u64, u64)>,
    pub estimated_wire_bytes: u64,
}

/// Transfer savings and strategy breakdown for a [`StaticHttpFetchPlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticHttpTransferAccounting {
    pub raw_target_bytes: u64,
    pub planned_wire_bytes: u64,
    pub coalesced_gap_bytes: u64,
    pub elided_blob_count: u64,
    pub local_target_hit_count: u64,
    pub patch_blob_count: u64,
    pub chunk_pack_blob_count: u64,
    pub fallback_blob_count: u64,
}

impl StaticHttpTransferAccounting {
    /// Bytes saved relative to fetching raw target blobs (`raw_target_bytes - planned_wire_bytes`,
    /// floored at 0).
    pub fn saved_bytes(&self) -> u64 {
        self.raw_target_bytes.saturating_sub(self.planned_wire_bytes)
    }

    /// Planned wire bytes expressed in basis points of `raw_target_bytes`
    /// (`10_000` = 100%). Returns `0` if `raw_target_bytes == 0`.
    pub fn wire_ratio_bps(&self) -> u32 {
        if self.raw_target_bytes == 0 {
            return 0;
        }
        let scaled = u128::from(self.planned_wire_bytes)
            .saturating_mul(BASIS_POINTS_SCALE)
            .saturating_div(u128::from(self.raw_target_bytes));
        u32::try_from(scaled).unwrap_or(u32::MAX)
    }
}

/// Deterministic static-HTTP fetch plan produced by [`plan_static_http_fetch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticHttpFetchPlan {
    pub base_manifest_digest: [u8; 32],
    pub target_manifest_digest: [u8; 32],
    pub http_ranges: Vec<CoalescedHttpRangeRequest>,
    pub full_nar_requests: Vec<FullNarHttpRequest>,
    pub expected_fallbacks: Vec<ExpectedFallbackPath>,
    pub accounting: StaticHttpTransferAccounting,
}

#[derive(Debug, Clone)]
struct PendingRangeItem {
    blob_path: String,
    target_digest: [u8; 32],
    byte_offset: u64,
    byte_len: u64,
    kind: PlannedRangeKind,
}

/// Plan an ordered, range-coalesced static-HTTP fetch for `manifest` given the
/// digests already present locally (`local_have_digests`).
pub fn plan_static_http_fetch(
    manifest: &BaseRelativeManifestV2,
    local_have_digests: &BTreeSet<[u8; 32]>,
    limits: &StaticHttpFetchLimits,
) -> Result<StaticHttpFetchPlan, ZstdPatchCoreError> {
    manifest.validate(limits)?;

    let mut pending_by_pack: BTreeMap<String, Vec<PendingRangeItem>> = BTreeMap::new();
    let mut full_nar_requests = Vec::new();
    let mut expected_fallbacks = Vec::new();

    let mut raw_target_bytes = 0_u64;
    let mut nar_wire_bytes = 0_u64;
    let mut local_target_hit_count = 0_u64;
    let mut patch_blob_count = 0_u64;
    let mut chunk_pack_blob_count = 0_u64;
    let mut fallback_blob_count = 0_u64;

    // Sort changed blobs deterministically by path so plan output does not
    // depend on caller iteration order.
    let mut sorted_entries: Vec<&BaseRelativeBlobEntry> = manifest.changed_blobs.iter().collect();
    sorted_entries.sort_by(|left, right| left.path.cmp(&right.path));

    for entry in sorted_entries {
        raw_target_bytes = checked_add_u64(raw_target_bytes, entry.target_size, "raw_target_bytes")?;

        if local_have_digests.contains(&entry.target_digest) {
            local_target_hit_count = local_target_hit_count.saturating_add(1);
            continue;
        }

        match &entry.strategy {
            StaticHttpBlobStrategy::ZstdPatchRange {
                pack_rel_path,
                byte_offset,
                byte_len,
                ..
            } => {
                let required_base = entry.base_digest.ok_or_else(|| ZstdPatchCoreError::PatchStrategyMismatch {
                    path: entry.path.clone(),
                    detail: "ZstdPatchRange requires base_digest",
                })?;

                if local_have_digests.contains(&required_base) {
                    patch_blob_count = patch_blob_count.saturating_add(1);
                    pending_by_pack.entry(pack_rel_path.clone()).or_default().push(PendingRangeItem {
                        blob_path: entry.path.clone(),
                        target_digest: entry.target_digest,
                        byte_offset: *byte_offset,
                        byte_len: *byte_len,
                        kind: PlannedRangeKind::ZstdPatch,
                    });
                    expected_fallbacks
                        .push(build_expected_fallback(entry, PlannedFallbackReason::OnPatchVerificationFailure));
                } else {
                    fallback_blob_count = fallback_blob_count.saturating_add(1);
                    let fallback_record = build_expected_fallback(entry, PlannedFallbackReason::MissingLocalBase {
                        required_base_digest: required_base,
                    });
                    match &entry.fallback {
                        Some(StaticHttpFallbackSource::ChunkPackRange {
                            pack_rel_path: fb_pack,
                            byte_offset: fb_offset,
                            byte_len: fb_len,
                        }) => {
                            pending_by_pack.entry(fb_pack.clone()).or_default().push(PendingRangeItem {
                                blob_path: entry.path.clone(),
                                target_digest: entry.target_digest,
                                byte_offset: *fb_offset,
                                byte_len: *fb_len,
                                kind: PlannedRangeKind::FallbackChunkPack,
                            });
                        }
                        Some(StaticHttpFallbackSource::FullNar { nar_rel_path, nar_size }) => {
                            nar_wire_bytes = checked_add_u64(nar_wire_bytes, *nar_size, "nar_wire_bytes")?;
                            full_nar_requests.push(FullNarHttpRequest {
                                blob_path: entry.path.clone(),
                                target_digest: entry.target_digest,
                                nar_rel_path: nar_rel_path.clone(),
                                nar_size: *nar_size,
                            });
                        }
                        None => {
                            nar_wire_bytes = checked_add_u64(nar_wire_bytes, entry.target_size, "nar_wire_bytes")?;
                            full_nar_requests.push(FullNarHttpRequest {
                                blob_path: entry.path.clone(),
                                target_digest: entry.target_digest,
                                nar_rel_path: fallback_record.fallback_rel_path.clone(),
                                nar_size: entry.target_size,
                            });
                        }
                    }
                    expected_fallbacks.push(fallback_record);
                }
            }
            StaticHttpBlobStrategy::ChunkPackRange {
                pack_rel_path,
                byte_offset,
                byte_len,
            } => {
                chunk_pack_blob_count = chunk_pack_blob_count.saturating_add(1);
                pending_by_pack.entry(pack_rel_path.clone()).or_default().push(PendingRangeItem {
                    blob_path: entry.path.clone(),
                    target_digest: entry.target_digest,
                    byte_offset: *byte_offset,
                    byte_len: *byte_len,
                    kind: PlannedRangeKind::ChunkPack,
                });
            }
            StaticHttpBlobStrategy::FullNarFallback { nar_rel_path, nar_size } => {
                fallback_blob_count = fallback_blob_count.saturating_add(1);
                nar_wire_bytes = checked_add_u64(nar_wire_bytes, *nar_size, "nar_wire_bytes")?;
                full_nar_requests.push(FullNarHttpRequest {
                    blob_path: entry.path.clone(),
                    target_digest: entry.target_digest,
                    nar_rel_path: nar_rel_path.clone(),
                    nar_size: *nar_size,
                });
                expected_fallbacks.push(ExpectedFallbackPath {
                    blob_path: entry.path.clone(),
                    target_digest: entry.target_digest,
                    reason: PlannedFallbackReason::ManifestRequestedFullNar,
                    fallback_rel_path: nar_rel_path.clone(),
                    fallback_byte_range: None,
                    estimated_wire_bytes: *nar_size,
                });
            }
        }
    }

    let mut http_ranges = Vec::new();
    let mut range_wire_bytes = 0_u64;
    let mut coalesced_gap_bytes = 0_u64;

    for (pack_rel_path, mut items) in pending_by_pack {
        items.sort_by(|left, right| {
            left.byte_offset
                .cmp(&right.byte_offset)
                .then_with(|| left.byte_len.cmp(&right.byte_len))
                .then_with(|| left.blob_path.cmp(&right.blob_path))
        });

        let coalesced = coalesce_pack_ranges(&pack_rel_path, &items, limits)?;
        for request in coalesced {
            range_wire_bytes = checked_add_u64(range_wire_bytes, request.byte_len, "range_wire_bytes")?;
            coalesced_gap_bytes =
                checked_add_u64(coalesced_gap_bytes, request.gap_overhead_bytes, "coalesced_gap_bytes")?;
            http_ranges.push(request);
            if http_ranges.len() > limits.max_http_ranges {
                return Err(ZstdPatchCoreError::TooManyHttpRanges {
                    count: http_ranges.len(),
                    max: limits.max_http_ranges,
                });
            }
        }
    }

    let planned_wire_bytes = checked_add_u64(range_wire_bytes, nar_wire_bytes, "planned_wire_bytes")?;

    Ok(StaticHttpFetchPlan {
        base_manifest_digest: manifest.base_manifest_digest,
        target_manifest_digest: manifest.target_manifest_digest,
        http_ranges,
        full_nar_requests,
        expected_fallbacks,
        accounting: StaticHttpTransferAccounting {
            raw_target_bytes,
            planned_wire_bytes,
            coalesced_gap_bytes,
            elided_blob_count: manifest.elided_unchanged_paths.len() as u64,
            local_target_hit_count,
            patch_blob_count,
            chunk_pack_blob_count,
            fallback_blob_count,
        },
    })
}

fn coalesce_pack_ranges(
    pack_rel_path: &str,
    items: &[PendingRangeItem],
    limits: &StaticHttpFetchLimits,
) -> Result<Vec<CoalescedHttpRangeRequest>, ZstdPatchCoreError> {
    let mut requests = Vec::new();
    let mut current: Option<CoalescedHttpRangeRequest> = None;

    for item in items {
        let item_end = checked_add_u64(item.byte_offset, item.byte_len, "range end")?;
        match current.take() {
            None => {
                current = Some(CoalescedHttpRangeRequest {
                    pack_rel_path: pack_rel_path.to_string(),
                    byte_offset: item.byte_offset,
                    byte_len: item.byte_len,
                    gap_overhead_bytes: 0,
                    slices: alloc::vec![PlannedRangeSlice {
                        blob_path: item.blob_path.clone(),
                        target_digest: item.target_digest,
                        pack_byte_offset: item.byte_offset,
                        relative_offset_in_range: 0,
                        byte_len: item.byte_len,
                        kind: item.kind,
                    }],
                });
            }
            Some(mut active) => {
                let active_end = checked_add_u64(active.byte_offset, active.byte_len, "active range end")?;
                let gap = item.byte_offset.saturating_sub(active_end);
                let merged_end = active_end.max(item_end);
                let merged_len = merged_end.saturating_sub(active.byte_offset);

                if gap <= limits.max_coalesced_gap_bytes && merged_len <= limits.max_coalesced_range_bytes {
                    active.byte_len = merged_len;
                    active.gap_overhead_bytes = checked_add_u64(active.gap_overhead_bytes, gap, "gap_overhead_bytes")?;
                    active.slices.push(PlannedRangeSlice {
                        blob_path: item.blob_path.clone(),
                        target_digest: item.target_digest,
                        pack_byte_offset: item.byte_offset,
                        relative_offset_in_range: item.byte_offset.saturating_sub(active.byte_offset),
                        byte_len: item.byte_len,
                        kind: item.kind,
                    });
                    current = Some(active);
                } else {
                    requests.push(active);
                    current = Some(CoalescedHttpRangeRequest {
                        pack_rel_path: pack_rel_path.to_string(),
                        byte_offset: item.byte_offset,
                        byte_len: item.byte_len,
                        gap_overhead_bytes: 0,
                        slices: alloc::vec![PlannedRangeSlice {
                            blob_path: item.blob_path.clone(),
                            target_digest: item.target_digest,
                            pack_byte_offset: item.byte_offset,
                            relative_offset_in_range: 0,
                            byte_len: item.byte_len,
                            kind: item.kind,
                        }],
                    });
                }
            }
        }
    }

    if let Some(active) = current {
        requests.push(active);
    }

    Ok(requests)
}

fn build_expected_fallback(entry: &BaseRelativeBlobEntry, reason: PlannedFallbackReason) -> ExpectedFallbackPath {
    match &entry.fallback {
        Some(StaticHttpFallbackSource::ChunkPackRange {
            pack_rel_path,
            byte_offset,
            byte_len,
        }) => ExpectedFallbackPath {
            blob_path: entry.path.clone(),
            target_digest: entry.target_digest,
            reason,
            fallback_rel_path: pack_rel_path.clone(),
            fallback_byte_range: Some((*byte_offset, *byte_len)),
            estimated_wire_bytes: *byte_len,
        },
        Some(StaticHttpFallbackSource::FullNar { nar_rel_path, nar_size }) => ExpectedFallbackPath {
            blob_path: entry.path.clone(),
            target_digest: entry.target_digest,
            reason,
            fallback_rel_path: nar_rel_path.clone(),
            fallback_byte_range: None,
            estimated_wire_bytes: *nar_size,
        },
        None => ExpectedFallbackPath {
            blob_path: entry.path.clone(),
            target_digest: entry.target_digest,
            reason,
            fallback_rel_path: default_nar_fallback_rel_path(entry.target_digest),
            fallback_byte_range: None,
            estimated_wire_bytes: entry.target_size,
        },
    }
}

/// Deterministic content-addressed fallback NAR path derived from `target_digest`.
pub fn default_nar_fallback_rel_path(target_digest: [u8; 32]) -> String {
    let hex = format_delta_digest_hex(&DeltaDigest(target_digest));
    format!("nar/{hex}.nar")
}

fn validate_blob_strategy(
    entry: &BaseRelativeBlobEntry,
    patch_limits: &ZstdPatchLimits,
) -> Result<(), ZstdPatchCoreError> {
    match &entry.strategy {
        StaticHttpBlobStrategy::ZstdPatchRange {
            pack_rel_path,
            byte_offset,
            byte_len,
            delta_header,
        } => {
            validate_relative_path("ZstdPatchRange.pack_rel_path", pack_rel_path)?;
            validate_byte_range(pack_rel_path, *byte_offset, *byte_len)?;
            delta_header.validate(patch_limits)?;
            let expected_wire_bytes = delta_header.total_wire_bytes()?;
            if *byte_len != expected_wire_bytes {
                return Err(ZstdPatchCoreError::PatchStrategyMismatch {
                    path: entry.path.clone(),
                    detail: "byte_len does not match delta_header.total_wire_bytes()",
                });
            }
            let Some(base_digest) = entry.base_digest else {
                return Err(ZstdPatchCoreError::PatchStrategyMismatch {
                    path: entry.path.clone(),
                    detail: "ZstdPatchRange requires entry.base_digest to be Some",
                });
            };
            if delta_header.base_digest != base_digest {
                return Err(ZstdPatchCoreError::PatchStrategyMismatch {
                    path: entry.path.clone(),
                    detail: "delta_header.base_digest does not match entry.base_digest",
                });
            }
            if delta_header.target_digest != entry.target_digest {
                return Err(ZstdPatchCoreError::PatchStrategyMismatch {
                    path: entry.path.clone(),
                    detail: "delta_header.target_digest does not match entry.target_digest",
                });
            }
            if delta_header.target_size != entry.target_size {
                return Err(ZstdPatchCoreError::PatchStrategyMismatch {
                    path: entry.path.clone(),
                    detail: "delta_header.target_size does not match entry.target_size",
                });
            }
        }
        StaticHttpBlobStrategy::ChunkPackRange {
            pack_rel_path,
            byte_offset,
            byte_len,
        } => {
            validate_relative_path("ChunkPackRange.pack_rel_path", pack_rel_path)?;
            validate_byte_range(pack_rel_path, *byte_offset, *byte_len)?;
        }
        StaticHttpBlobStrategy::FullNarFallback { nar_rel_path, nar_size } => {
            validate_relative_path("FullNarFallback.nar_rel_path", nar_rel_path)?;
            if *nar_size == 0 && entry.target_size > 0 {
                return Err(ZstdPatchCoreError::InvalidByteRange {
                    pack_rel_path: nar_rel_path.clone(),
                    byte_offset: 0,
                    byte_len: *nar_size,
                });
            }
        }
    }
    Ok(())
}

fn validate_fallback_source(fallback: &StaticHttpFallbackSource) -> Result<(), ZstdPatchCoreError> {
    match fallback {
        StaticHttpFallbackSource::ChunkPackRange {
            pack_rel_path,
            byte_offset,
            byte_len,
        } => {
            validate_relative_path("fallback.pack_rel_path", pack_rel_path)?;
            validate_byte_range(pack_rel_path, *byte_offset, *byte_len)?;
        }
        StaticHttpFallbackSource::FullNar { nar_rel_path, .. } => {
            validate_relative_path("fallback.nar_rel_path", nar_rel_path)?;
        }
    }
    Ok(())
}

fn validate_byte_range(pack_rel_path: &str, byte_offset: u64, byte_len: u64) -> Result<(), ZstdPatchCoreError> {
    if byte_len == 0 || byte_offset.checked_add(byte_len).is_none() {
        return Err(ZstdPatchCoreError::InvalidByteRange {
            pack_rel_path: pack_rel_path.to_string(),
            byte_offset,
            byte_len,
        });
    }
    Ok(())
}

fn validate_relative_path(field: &'static str, path: &str) -> Result<(), ZstdPatchCoreError> {
    if path.is_empty()
        || path.len() > MAX_RELATIVE_PATH_BYTES
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.contains('\0')
    {
        return Err(ZstdPatchCoreError::InvalidRelativePath {
            field,
            path: path.to_string(),
        });
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ZstdPatchCoreError::InvalidRelativePath {
                field,
                path: path.to_string(),
            });
        }
    }
    Ok(())
}

fn checked_add_u64(left: u64, right: u64, context: &'static str) -> Result<u64, ZstdPatchCoreError> {
    left.checked_add(right).ok_or(ZstdPatchCoreError::ArithmeticOverflow { context })
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeSet;
    use alloc::vec;

    use super::*;

    fn sample_header(
        base_digest: [u8; 32],
        target_digest: [u8; 32],
        base_size: u64,
        target_size: u64,
        payload_len: u64,
    ) -> ZstdPatchDeltaHeader {
        ZstdPatchDeltaHeader::new(
            DEFAULT_ZSTD_COMPRESSION_LEVEL,
            base_digest,
            target_digest,
            base_size,
            target_size,
            payload_len,
            blake3_digest(b"sample-payload"),
        )
        .expect("valid sample header")
    }

    #[test]
    fn header_round_trip_and_strict_validation() {
        let limits = ZstdPatchLimits::default();
        let header = sample_header([0x11; 32], [0x22; 32], 1_048_576, 1_052_000, 4_096);
        let bytes = header.to_bytes();
        assert_eq!(bytes.len(), ZSTD_PATCH_HEADER_BYTES);
        let decoded = ZstdPatchDeltaHeader::from_bytes(&bytes, &limits).expect("decode header");
        assert_eq!(decoded, header);

        // Wrong magic fails closed.
        let mut bad_magic = bytes;
        bad_magic[0] = b'X';
        assert!(matches!(
            ZstdPatchDeltaHeader::from_bytes(&bad_magic, &limits),
            Err(ZstdPatchCoreError::InvalidMagic { .. })
        ));

        // Unsupported version fails closed.
        let mut bad_ver = bytes;
        bad_ver[8] = 99;
        assert!(matches!(
            ZstdPatchDeltaHeader::from_bytes(&bad_ver, &limits),
            Err(ZstdPatchCoreError::UnsupportedVersion {
                expected: 1,
                actual: 99,
            })
        ));

        // Target size over limit fails closed.
        let tight = ZstdPatchLimits {
            max_target_blob_bytes: 1_024,
            ..ZstdPatchLimits::default()
        };
        assert!(matches!(
            ZstdPatchDeltaHeader::from_bytes(&bytes, &tight),
            Err(ZstdPatchCoreError::TargetSizeExceedsLimit {
                size: 1_052_000,
                max: 1_024,
            })
        ));
    }

    #[test]
    fn window_log_covers_combined_base_and_target() {
        assert_eq!(compute_patch_window_log(128, 128, DEFAULT_MAX_ZSTD_WINDOW_LOG).unwrap(), MIN_ZSTD_WINDOW_LOG);
        assert_eq!(compute_patch_window_log(1024 * 1024, 1024 * 1024, DEFAULT_MAX_ZSTD_WINDOW_LOG).unwrap(), 22);
        assert_eq!(
            compute_patch_window_log(
                DEFAULT_MAX_BASE_BLOB_BYTES,
                DEFAULT_MAX_TARGET_BLOB_BYTES,
                DEFAULT_MAX_ZSTD_WINDOW_LOG,
            )
            .unwrap(),
            28
        );
    }

    #[test]
    fn static_http_plan_coalesces_adjacent_ranges_and_accounts_elided_paths() {
        let base_a = [0x01; 32];
        let target_a = [0xA1; 32];
        let base_b = [0x02; 32];
        let target_b = [0xB2; 32];
        let base_c = [0x03; 32];
        let target_c = [0xC3; 32];

        let hdr_a = sample_header(base_a, target_a, 500_000, 500_000, 8_000);
        let hdr_b = sample_header(base_b, target_b, 500_000, 500_000, 9_000);
        let hdr_c = sample_header(base_c, target_c, 250_000, 250_000, 4_000);

        let len_a = hdr_a.total_wire_bytes().unwrap();
        let len_b = hdr_b.total_wire_bytes().unwrap();
        let len_c = hdr_c.total_wire_bytes().unwrap();

        let mut elided = BTreeSet::new();
        elided.insert("lib/unchanged".to_string());
        elided.insert("share/doc".to_string());

        let manifest = BaseRelativeManifestV2::new([0x10; 32], [0x20; 32], elided, vec![
            BaseRelativeBlobEntry {
                path: "bin/app-a".to_string(),
                base_digest: Some(base_a),
                target_digest: target_a,
                target_size: 500_000,
                strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path: "packs/delta-000.pack".to_string(),
                    byte_offset: 0,
                    byte_len: len_a,
                    delta_header: hdr_a,
                },
                fallback: Some(StaticHttpFallbackSource::FullNar {
                    nar_rel_path: "nar/app-a.nar".to_string(),
                    nar_size: 500_512,
                }),
            },
            BaseRelativeBlobEntry {
                path: "bin/app-b".to_string(),
                base_digest: Some(base_b),
                target_digest: target_b,
                target_size: 500_000,
                strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path: "packs/delta-000.pack".to_string(),
                    byte_offset: len_a + 1_024, // small gap <= 64 KiB -> coalesces
                    byte_len: len_b,
                    delta_header: hdr_b,
                },
                fallback: None,
            },
            BaseRelativeBlobEntry {
                path: "bin/app-c".to_string(),
                base_digest: Some(base_c),
                target_digest: target_c,
                target_size: 250_000,
                strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path: "packs/delta-000.pack".to_string(),
                    byte_offset: 500_000,
                    byte_len: len_c,
                    delta_header: hdr_c,
                },
                fallback: Some(StaticHttpFallbackSource::FullNar {
                    nar_rel_path: "nar/app-c.nar".to_string(),
                    nar_size: 250_256,
                }),
            },
        ]);

        // Local store has base_a and base_b, but lacks base_c.
        let mut have = BTreeSet::new();
        have.insert(base_a);
        have.insert(base_b);

        let plan =
            plan_static_http_fetch(&manifest, &have, &StaticHttpFetchLimits::default()).expect("plan should succeed");

        assert_eq!(plan.http_ranges.len(), 1);
        assert_eq!(plan.http_ranges[0].slices.len(), 2);
        assert_eq!(plan.http_ranges[0].gap_overhead_bytes, 1_024);
        assert_eq!(plan.http_ranges[0].byte_len, len_a + 1_024 + len_b);
        assert_eq!(plan.full_nar_requests.len(), 1);
        assert_eq!(plan.full_nar_requests[0].nar_rel_path, "nar/app-c.nar");
        assert_eq!(plan.accounting.elided_blob_count, 2);
        assert_eq!(plan.accounting.patch_blob_count, 2);
        assert_eq!(plan.accounting.fallback_blob_count, 1);
        assert_eq!(plan.accounting.raw_target_bytes, 1_250_000);
        assert_eq!(plan.accounting.planned_wire_bytes, (len_a + 1_024 + len_b) + 250_256);
    }
}
