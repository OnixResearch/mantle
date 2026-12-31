//! Std-facing `zstd --patch-from` (`delta.v1`) encoder, fail-closed verified
//! decoder, deterministic chunk/NAR fallback applicator, and JSON codec for
//! `BaseRelativeManifestV2` (`manifest.v2`).
//!
//! Zero `unsafe` code: uses `zstd::zstd_safe::{CCtx, DCtx}` with raw content
//! prefix (`ref_prefix`), bounded `WindowLog`, streaming output capping, and
//! mandatory BLAKE3 verification of base, compressed payload, and reconstructed
//! target bytes.

use std::collections::BTreeSet;

use crunch_delta_core::BaseRelativeBlobEntry;
use crunch_delta_core::BaseRelativeManifestV2;
use crunch_delta_core::DEFAULT_ZSTD_COMPRESSION_LEVEL;
use crunch_delta_core::MAX_ZSTD_COMPRESSION_LEVEL;
use crunch_delta_core::MIN_ZSTD_COMPRESSION_LEVEL;
use crunch_delta_core::StaticHttpBlobStrategy;
use crunch_delta_core::StaticHttpFallbackSource;
use crunch_delta_core::StaticHttpFetchLimits;
use crunch_delta_core::ZSTD_PATCH_HEADER_BYTES;
use crunch_delta_core::ZstdPatchCoreError;
use crunch_delta_core::ZstdPatchDeltaHeader;
use crunch_delta_core::ZstdPatchLimits;
use crunch_delta_core::blake3_digest;
use crunch_delta_core::compute_patch_window_log;
use crunch_delta_core::format_delta_digest_hex;
use crunch_delta_core::parse_delta_digest_hex;
use crunch_delta_core::verify_delta_payload_digest;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;
use zstd::zstd_safe;
use zstd::zstd_safe::CCtx;
use zstd::zstd_safe::CParameter;
use zstd::zstd_safe::DCtx;
use zstd::zstd_safe::DParameter;
use zstd::zstd_safe::InBuffer;
use zstd::zstd_safe::OutBuffer;

const STREAM_DECOMPRESS_CHUNK_BYTES: usize = 64 * 1024;
const INITIAL_OUTPUT_PREALLOC_CAP_BYTES: usize = 64 * 1024;

/// Configuration for encoding `delta.v1` `zstd --patch-from` blob deltas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZstdPatchConfig {
    pub compression_level: i32,
    pub limits: ZstdPatchLimits,
    pub reject_non_beneficial: bool,
    pub enable_long_distance_matching: bool,
}

impl Default for ZstdPatchConfig {
    fn default() -> Self {
        Self {
            compression_level: DEFAULT_ZSTD_COMPRESSION_LEVEL,
            limits: ZstdPatchLimits::default(),
            reject_non_beneficial: false,
            enable_long_distance_matching: true,
        }
    }
}

impl ZstdPatchConfig {
    /// Strict production preset that rejects deltas not strictly smaller on the
    /// wire than standalone zstd compression of the target blob.
    pub fn strict() -> Self {
        Self {
            reject_non_beneficial: true,
            ..Self::default()
        }
    }
}

/// Encoded `delta.v1` wire blob (`header || compressed_payload`) plus metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZstdPatchDeltaBlob {
    pub header: ZstdPatchDeltaHeader,
    pub wire_bytes: Vec<u8>,
    pub standalone_zstd_bytes: Option<usize>,
}

impl ZstdPatchDeltaBlob {
    /// Return the raw compressed zstd payload slice following the fixed header.
    pub fn payload(&self) -> &[u8] {
        &self.wire_bytes[ZSTD_PATCH_HEADER_BYTES..]
    }

    /// Total wire length in bytes (`ZSTD_PATCH_HEADER_BYTES + payload.len()`).
    pub fn wire_len(&self) -> usize {
        self.wire_bytes.len()
    }
}

/// Fail-closed error type for `delta.v1` encoding, decoding, fallback
/// application, and `manifest.v2` JSON serialization.
#[derive(Debug, Error)]
pub enum ZstdPatchError {
    #[error(transparent)]
    Core(#[from] ZstdPatchCoreError),

    #[error("failed to allocate zstd codec context")]
    ContextAllocationFailed,

    #[error("zstd compression failed: {detail}")]
    ZstdCompressFailed { detail: String },

    #[error("zstd decompression failed: {detail}")]
    ZstdDecompressFailed { detail: String },

    #[error("zstd frame header is corrupt or unreadable")]
    ZstdFrameCorrupt,

    #[error("zstd frame is missing required content size header")]
    MissingFrameContentSize,

    #[error("truncated zstd frame inside delta payload")]
    TruncatedZstdFrame,

    #[error("trailing bytes after completed zstd frame (consumed {consumed} of {total} bytes)")]
    TrailingFrameData { consumed: usize, total: usize },

    #[error("base blob size mismatch: header declared {expected} bytes, got {actual}")]
    BaseSizeMismatch { expected: u64, actual: usize },

    #[error("base blob BLAKE3 digest mismatch")]
    BaseDigestMismatch { expected: [u8; 32], actual: [u8; 32] },

    #[error("zstd frame content size {frame_content_size} mismatches header target_size {header_target_size}")]
    FrameSizeMismatch {
        header_target_size: u64,
        frame_content_size: u64,
    },

    #[error("decompression bomb detected: output size {declared_size} exceeds maximum {max_allowed}")]
    DecompressionBomb { declared_size: u64, max_allowed: u64 },

    #[error("reconstructed target size mismatch: expected {expected} bytes, got {actual}")]
    TargetSizeMismatch { expected: u64, actual: usize },

    #[error("reconstructed target BLAKE3 digest mismatch")]
    TargetDigestMismatch { expected: [u8; 32], actual: [u8; 32] },

    #[error("non-beneficial delta: delta wire size {delta_wire_bytes} >= standalone zstd size {standalone_zstd_bytes}")]
    NonBeneficialDelta {
        delta_wire_bytes: usize,
        standalone_zstd_bytes: usize,
    },

    #[error("HTTP range fetch failed for '{pack_rel_path}' ({byte_offset}+{byte_len}): {detail}")]
    HttpRangeFetchFailed {
        pack_rel_path: String,
        byte_offset: u64,
        byte_len: u64,
        detail: String,
    },

    #[error("fallback payload size mismatch: expected {expected} bytes, got {actual}")]
    FallbackTargetSizeMismatch { expected: u64, actual: usize },

    #[error("fallback payload BLAKE3 digest mismatch")]
    FallbackTargetDigestMismatch { expected: [u8; 32], actual: [u8; 32] },

    #[error("fallback payload fetch failed: {detail}")]
    FallbackFetchFailed { detail: String },

    #[error("manifest.v2 JSON serialization/deserialization failed: {0}")]
    ManifestJson(#[from] serde_json::Error),

    #[error("invalid manifest.v2 JSON field '{field}': {detail}")]
    InvalidManifestJsonField { field: &'static str, detail: String },
}

/// Typed reason explaining why static-HTTP blob application fell back from a
/// `ZstdPatchRange` to a verified chunk-pack or full-NAR payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaFallbackReason {
    StrategyRequestedFallback,
    MissingLocalBase { required_base_digest: [u8; 32] },
    TruncatedHttpRange { expected_bytes: u64, actual_bytes: usize },
    HttpRangeFetchError { detail: String },
    CorruptDeltaHeader { detail: String },
    BaseDigestMismatch,
    PayloadDigestMismatch,
    DecompressionBomb { declared_size: u64, max_allowed: u64 },
    TargetSizeMismatch { expected: u64, actual: usize },
    TargetDigestMismatch,
    ZstdDecompressFailed { detail: String },
}

/// Source that ultimately produced the verified target blob bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticHttpBlobSource {
    ZstdPatch,
    ChunkPackFallback,
    FullNarFallback,
}

/// Verified outcome of [`apply_static_http_blob_with_fallback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticHttpBlobApplyOutcome {
    pub bytes: Vec<u8>,
    pub source: StaticHttpBlobSource,
    pub fallback_reason: Option<DeltaFallbackReason>,
    pub wire_bytes_consumed: u64,
}

/// Compress `target` with standalone zstd (no base prefix) using the same frame
/// flags (`ContentSizeFlag`, `ChecksumFlag`) for apples-to-apples comparisons.
pub fn encode_standalone_zstd(target: &[u8], compression_level: i32) -> Result<Vec<u8>, ZstdPatchError> {
    if !(MIN_ZSTD_COMPRESSION_LEVEL..=MAX_ZSTD_COMPRESSION_LEVEL).contains(&compression_level) {
        return Err(ZstdPatchCoreError::InvalidCompressionLevel {
            level: compression_level,
            min: MIN_ZSTD_COMPRESSION_LEVEL,
            max: MAX_ZSTD_COMPRESSION_LEVEL,
        }
        .into());
    }

    let mut cctx = CCtx::try_create().ok_or(ZstdPatchError::ContextAllocationFailed)?;
    cctx.set_parameter(CParameter::CompressionLevel(compression_level)).map_err(map_zstd_compress_err)?;
    cctx.set_parameter(CParameter::ContentSizeFlag(true)).map_err(map_zstd_compress_err)?;
    cctx.set_parameter(CParameter::ChecksumFlag(true)).map_err(map_zstd_compress_err)?;

    let bound = zstd_safe::compress_bound(target.len());
    let mut compressed = Vec::with_capacity(bound);
    let _written = cctx.compress2(&mut compressed, target).map_err(map_zstd_compress_err)?;
    Ok(compressed)
}

/// Encode a `delta.v1` blob delta transforming `base` into `target` using
/// `zstd::zstd_safe::CCtx::ref_prefix(base)` (exact `zstd --patch-from`
/// raw-prefix semantics).
pub fn encode_zstd_patch_delta(
    base: &[u8],
    target: &[u8],
    config: &ZstdPatchConfig,
) -> Result<ZstdPatchDeltaBlob, ZstdPatchError> {
    config.limits.validate()?;
    if !(MIN_ZSTD_COMPRESSION_LEVEL..=MAX_ZSTD_COMPRESSION_LEVEL).contains(&config.compression_level) {
        return Err(ZstdPatchCoreError::InvalidCompressionLevel {
            level: config.compression_level,
            min: MIN_ZSTD_COMPRESSION_LEVEL,
            max: MAX_ZSTD_COMPRESSION_LEVEL,
        }
        .into());
    }

    let base_len = base.len() as u64;
    let target_len = target.len() as u64;

    if base_len > config.limits.max_base_blob_bytes {
        return Err(ZstdPatchCoreError::BaseSizeExceedsLimit {
            size: base_len,
            max: config.limits.max_base_blob_bytes,
        }
        .into());
    }
    if target_len > config.limits.max_target_blob_bytes {
        return Err(ZstdPatchCoreError::TargetSizeExceedsLimit {
            size: target_len,
            max: config.limits.max_target_blob_bytes,
        }
        .into());
    }

    let window_log = compute_patch_window_log(base_len, target_len, config.limits.max_window_log)?;

    // Zstd's `ZSTD_window_update` discards the `ref_prefix` dictionary if the
    // prefix and input memory ranges overlap (e.g., `encode(buf, buf)`). Copy
    // only on actual address-range overlap so disjoint slices pay zero copy.
    // Declared before `cctx` so `cctx` drops first.
    let owned_disjoint_base = if slices_overlap_in_memory(base, target) {
        Some(base.to_vec())
    } else {
        None
    };
    let effective_base = owned_disjoint_base.as_deref().unwrap_or(base);

    let mut cctx = CCtx::try_create().ok_or(ZstdPatchError::ContextAllocationFailed)?;
    cctx.set_parameter(CParameter::CompressionLevel(config.compression_level))
        .map_err(map_zstd_compress_err)?;
    cctx.set_parameter(CParameter::WindowLog(window_log)).map_err(map_zstd_compress_err)?;
    cctx.set_parameter(CParameter::ContentSizeFlag(true)).map_err(map_zstd_compress_err)?;
    cctx.set_parameter(CParameter::ChecksumFlag(true)).map_err(map_zstd_compress_err)?;
    if config.enable_long_distance_matching && base_len.saturating_add(target_len) > 0 {
        cctx.set_parameter(CParameter::EnableLongDistanceMatching(true)).map_err(map_zstd_compress_err)?;
    }
    cctx.ref_prefix(effective_base).map_err(map_zstd_compress_err)?;

    let bound = zstd_safe::compress_bound(target.len());
    let mut payload = Vec::with_capacity(bound);
    let _written = cctx.compress2(&mut payload, target).map_err(map_zstd_compress_err)?;

    let payload_len = payload.len() as u64;
    if payload_len == 0 {
        return Err(ZstdPatchCoreError::EmptyPayload.into());
    }
    if payload_len > config.limits.max_delta_payload_bytes {
        return Err(ZstdPatchCoreError::PayloadSizeExceedsLimit {
            size: payload_len,
            max: config.limits.max_delta_payload_bytes,
        }
        .into());
    }

    let total_delta_wire_bytes = ZSTD_PATCH_HEADER_BYTES.saturating_add(payload.len());
    let standalone_zstd_bytes = if config.reject_non_beneficial {
        let standalone = encode_standalone_zstd(target, config.compression_level)?;
        if total_delta_wire_bytes >= standalone.len() {
            return Err(ZstdPatchError::NonBeneficialDelta {
                delta_wire_bytes: total_delta_wire_bytes,
                standalone_zstd_bytes: standalone.len(),
            });
        }
        Some(standalone.len())
    } else {
        None
    };

    let base_digest = blake3_digest(base);
    let target_digest = blake3_digest(target);
    let payload_blake3 = blake3_digest(&payload);

    let header = ZstdPatchDeltaHeader::new(
        config.compression_level,
        base_digest,
        target_digest,
        base_len,
        target_len,
        payload_len,
        payload_blake3,
    )?;
    header.validate(&config.limits)?;

    let mut wire_bytes = Vec::with_capacity(total_delta_wire_bytes);
    wire_bytes.extend_from_slice(&header.to_bytes());
    wire_bytes.extend_from_slice(&payload);

    Ok(ZstdPatchDeltaBlob {
        header,
        wire_bytes,
        standalone_zstd_bytes,
    })
}

/// Decode and cryptographically verify a `delta.v1` wire blob against `base`.
///
/// Enforces fail-closed validation in strict order:
/// 1. Header magic, version, level, exact length, and size limits (zero output allocation before
///    checks pass).
/// 2. `base` length and BLAKE3 digest match `header.base_size` / `header.base_digest`.
/// 3. Compressed payload BLAKE3 digest matches `header.payload_blake3`.
/// 4. Zstd frame content size is present, within `limits.max_target_blob_bytes`, and equal to
///    `header.target_size`.
/// 5. Streaming decompression with strict upper-bound cap on output bytes (prevents decompression
///    bombs and avoids trusting forged target sizes for upfront allocation).
/// 6. Exact single-frame completion (no trailing garbage), exact output length, and final BLAKE3
///    verification against `header.target_digest`.
pub fn decode_and_verify_zstd_patch_delta(
    base: &[u8],
    delta_bytes: &[u8],
    limits: &ZstdPatchLimits,
) -> Result<Vec<u8>, ZstdPatchError> {
    limits.validate()?;
    let (header, payload) = ZstdPatchDeltaHeader::parse_delta_blob(delta_bytes, limits)?;

    if (base.len() as u64) != header.base_size {
        return Err(ZstdPatchError::BaseSizeMismatch {
            expected: header.base_size,
            actual: base.len(),
        });
    }
    let actual_base_digest = blake3_digest(base);
    if actual_base_digest != header.base_digest {
        return Err(ZstdPatchError::BaseDigestMismatch {
            expected: header.base_digest,
            actual: actual_base_digest,
        });
    }

    verify_delta_payload_digest(&header, payload)?;

    let frame_size = match zstd_safe::get_frame_content_size(payload) {
        Ok(Some(size)) => size,
        Ok(None) => return Err(ZstdPatchError::MissingFrameContentSize),
        Err(_) => return Err(ZstdPatchError::ZstdFrameCorrupt),
    };
    if frame_size > limits.max_target_blob_bytes {
        return Err(ZstdPatchError::DecompressionBomb {
            declared_size: frame_size,
            max_allowed: limits.max_target_blob_bytes,
        });
    }
    if frame_size != header.target_size {
        return Err(ZstdPatchError::FrameSizeMismatch {
            header_target_size: header.target_size,
            frame_content_size: frame_size,
        });
    }

    let expected_target_len = usize::try_from(header.target_size).map_err(|_| ZstdPatchError::DecompressionBomb {
        declared_size: header.target_size,
        max_allowed: limits.max_target_blob_bytes,
    })?;
    let max_target_len = usize::try_from(limits.max_target_blob_bytes).unwrap_or(usize::MAX);
    let hard_cap = expected_target_len.min(max_target_len);

    let window_log = compute_patch_window_log(header.base_size, header.target_size, limits.max_window_log)?;
    let mut dctx = DCtx::try_create().ok_or(ZstdPatchError::ContextAllocationFailed)?;
    dctx.set_parameter(DParameter::WindowLogMax(window_log)).map_err(map_zstd_decompress_err)?;
    dctx.ref_prefix(base).map_err(map_zstd_decompress_err)?;

    let mut output = Vec::with_capacity(hard_cap.min(INITIAL_OUTPUT_PREALLOC_CAP_BYTES));
    let mut scratch = vec![0_u8; STREAM_DECOMPRESS_CHUNK_BYTES];
    let mut in_buf = InBuffer::around(payload);

    loop {
        let mut out_buf = OutBuffer::around(&mut scratch[..]);
        let prev_in_pos = in_buf.pos;
        let remaining_hint = dctx.decompress_stream(&mut out_buf, &mut in_buf).map_err(map_zstd_decompress_err)?;
        let written = out_buf.pos();

        let next_len = output.len().checked_add(written).ok_or(ZstdPatchError::DecompressionBomb {
            declared_size: u64::MAX,
            max_allowed: limits.max_target_blob_bytes,
        })?;
        if next_len > hard_cap {
            return Err(ZstdPatchError::DecompressionBomb {
                declared_size: next_len as u64,
                max_allowed: hard_cap as u64,
            });
        }
        output.extend_from_slice(&scratch[..written]);

        if remaining_hint == 0 {
            if in_buf.pos != payload.len() {
                return Err(ZstdPatchError::TrailingFrameData {
                    consumed: in_buf.pos,
                    total: payload.len(),
                });
            }
            break;
        }
        if written == 0 && in_buf.pos == prev_in_pos {
            return Err(ZstdPatchError::TruncatedZstdFrame);
        }
    }

    if (output.len() as u64) != header.target_size {
        return Err(ZstdPatchError::TargetSizeMismatch {
            expected: header.target_size,
            actual: output.len(),
        });
    }
    let actual_target_digest = blake3_digest(&output);
    if actual_target_digest != header.target_digest {
        return Err(ZstdPatchError::TargetDigestMismatch {
            expected: header.target_digest,
            actual: actual_target_digest,
        });
    }

    Ok(output)
}

/// Apply a single [`BaseRelativeBlobEntry`] from static HTTP with deterministic,
/// verified fallback to chunk-pack or full-NAR bytes on ANY delta error.
pub fn apply_static_http_blob_with_fallback<FBase, FPatch, FFallback>(
    entry: &BaseRelativeBlobEntry,
    limits: &ZstdPatchLimits,
    mut load_local_base: FBase,
    mut fetch_patch_bytes: FPatch,
    mut fetch_fallback_bytes: FFallback,
) -> Result<StaticHttpBlobApplyOutcome, ZstdPatchError>
where
    FBase: FnMut([u8; 32]) -> Option<Vec<u8>>,
    FPatch: FnMut(&str, u64, u64) -> Result<Vec<u8>, ZstdPatchError>,
    FFallback:
        FnMut(&BaseRelativeBlobEntry, &DeltaFallbackReason) -> Result<(Vec<u8>, StaticHttpBlobSource), ZstdPatchError>,
{
    limits.validate()?;
    if entry.target_size > limits.max_target_blob_bytes {
        return Err(ZstdPatchCoreError::TargetSizeExceedsLimit {
            size: entry.target_size,
            max: limits.max_target_blob_bytes,
        }
        .into());
    }

    let mut patch_wire_bytes_attempted = 0_u64;

    let fallback_reason = match &entry.strategy {
        StaticHttpBlobStrategy::ZstdPatchRange {
            pack_rel_path,
            byte_offset,
            byte_len,
            delta_header,
        } => {
            match try_apply_zstd_patch_range(
                entry,
                pack_rel_path,
                *byte_offset,
                *byte_len,
                delta_header,
                limits,
                &mut load_local_base,
                &mut fetch_patch_bytes,
                &mut patch_wire_bytes_attempted,
            ) {
                Ok(reconstructed) => {
                    return Ok(StaticHttpBlobApplyOutcome {
                        bytes: reconstructed,
                        source: StaticHttpBlobSource::ZstdPatch,
                        fallback_reason: None,
                        wire_bytes_consumed: patch_wire_bytes_attempted,
                    });
                }
                Err(reason) => reason,
            }
        }
        StaticHttpBlobStrategy::ChunkPackRange { .. } | StaticHttpBlobStrategy::FullNarFallback { .. } => {
            DeltaFallbackReason::StrategyRequestedFallback
        }
    };

    let (fallback_bytes, fallback_source) = fetch_fallback_bytes(entry, &fallback_reason)?;
    let fallback_len = fallback_bytes.len() as u64;
    if fallback_len > limits.max_target_blob_bytes {
        return Err(ZstdPatchCoreError::TargetSizeExceedsLimit {
            size: fallback_len,
            max: limits.max_target_blob_bytes,
        }
        .into());
    }
    if fallback_len != entry.target_size {
        return Err(ZstdPatchError::FallbackTargetSizeMismatch {
            expected: entry.target_size,
            actual: fallback_bytes.len(),
        });
    }
    let actual_digest = blake3_digest(&fallback_bytes);
    if actual_digest != entry.target_digest {
        return Err(ZstdPatchError::FallbackTargetDigestMismatch {
            expected: entry.target_digest,
            actual: actual_digest,
        });
    }

    Ok(StaticHttpBlobApplyOutcome {
        bytes: fallback_bytes,
        source: fallback_source,
        fallback_reason: Some(fallback_reason),
        wire_bytes_consumed: patch_wire_bytes_attempted.saturating_add(fallback_len),
    })
}

#[allow(clippy::too_many_arguments)]
fn try_apply_zstd_patch_range<FBase, FPatch>(
    entry: &BaseRelativeBlobEntry,
    pack_rel_path: &str,
    byte_offset: u64,
    byte_len: u64,
    expected_header: &ZstdPatchDeltaHeader,
    limits: &ZstdPatchLimits,
    load_local_base: &mut FBase,
    fetch_patch_bytes: &mut FPatch,
    wire_bytes_attempted: &mut u64,
) -> Result<Vec<u8>, DeltaFallbackReason>
where
    FBase: FnMut([u8; 32]) -> Option<Vec<u8>>,
    FPatch: FnMut(&str, u64, u64) -> Result<Vec<u8>, ZstdPatchError>,
{
    let Some(required_base_digest) = entry.base_digest else {
        return Err(DeltaFallbackReason::CorruptDeltaHeader {
            detail: "ZstdPatchRange entry missing base_digest".to_string(),
        });
    };

    let Some(base_bytes) = load_local_base(required_base_digest) else {
        return Err(DeltaFallbackReason::MissingLocalBase { required_base_digest });
    };

    let delta_bytes = fetch_patch_bytes(pack_rel_path, byte_offset, byte_len).map_err(|err| {
        DeltaFallbackReason::HttpRangeFetchError {
            detail: err.to_string(),
        }
    })?;
    *wire_bytes_attempted = delta_bytes.len() as u64;

    if (delta_bytes.len() as u64) != byte_len {
        return Err(DeltaFallbackReason::TruncatedHttpRange {
            expected_bytes: byte_len,
            actual_bytes: delta_bytes.len(),
        });
    }

    let (parsed_header, _) =
        ZstdPatchDeltaHeader::parse_delta_blob(&delta_bytes, limits).map_err(map_core_error_to_fallback)?;
    if &parsed_header != expected_header {
        return Err(DeltaFallbackReason::CorruptDeltaHeader {
            detail: "wire delta header does not match manifest delta_header".to_string(),
        });
    }
    if parsed_header.target_digest != entry.target_digest {
        return Err(DeltaFallbackReason::TargetDigestMismatch);
    }
    if parsed_header.target_size != entry.target_size {
        return Err(DeltaFallbackReason::TargetSizeMismatch {
            expected: entry.target_size,
            actual: usize::try_from(parsed_header.target_size).unwrap_or(usize::MAX),
        });
    }

    let reconstructed =
        decode_and_verify_zstd_patch_delta(&base_bytes, &delta_bytes, limits).map_err(map_error_to_fallback)?;

    if (reconstructed.len() as u64) != entry.target_size {
        return Err(DeltaFallbackReason::TargetSizeMismatch {
            expected: entry.target_size,
            actual: reconstructed.len(),
        });
    }
    if blake3_digest(&reconstructed) != entry.target_digest {
        return Err(DeltaFallbackReason::TargetDigestMismatch);
    }

    Ok(reconstructed)
}

fn map_core_error_to_fallback(err: ZstdPatchCoreError) -> DeltaFallbackReason {
    match err {
        ZstdPatchCoreError::TruncatedDeltaBlob { expected_total, actual } => DeltaFallbackReason::TruncatedHttpRange {
            expected_bytes: expected_total,
            actual_bytes: actual,
        },
        ZstdPatchCoreError::PayloadDigestMismatch { .. } => DeltaFallbackReason::PayloadDigestMismatch,
        ZstdPatchCoreError::TargetSizeExceedsLimit { size, max } => DeltaFallbackReason::DecompressionBomb {
            declared_size: size,
            max_allowed: max,
        },
        other => DeltaFallbackReason::CorruptDeltaHeader {
            detail: other.to_string(),
        },
    }
}

fn map_error_to_fallback(err: ZstdPatchError) -> DeltaFallbackReason {
    match err {
        ZstdPatchError::Core(core_err) => map_core_error_to_fallback(core_err),
        ZstdPatchError::BaseDigestMismatch { .. } | ZstdPatchError::BaseSizeMismatch { .. } => {
            DeltaFallbackReason::BaseDigestMismatch
        }
        ZstdPatchError::DecompressionBomb {
            declared_size,
            max_allowed,
        } => DeltaFallbackReason::DecompressionBomb {
            declared_size,
            max_allowed,
        },
        ZstdPatchError::FrameSizeMismatch {
            header_target_size,
            frame_content_size,
        } => DeltaFallbackReason::TargetSizeMismatch {
            expected: header_target_size,
            actual: usize::try_from(frame_content_size).unwrap_or(usize::MAX),
        },
        ZstdPatchError::TargetSizeMismatch { expected, actual } => {
            DeltaFallbackReason::TargetSizeMismatch { expected, actual }
        }
        ZstdPatchError::TargetDigestMismatch { .. } => DeltaFallbackReason::TargetDigestMismatch,
        ZstdPatchError::ZstdDecompressFailed { detail } => DeltaFallbackReason::ZstdDecompressFailed { detail },
        ZstdPatchError::ZstdFrameCorrupt
        | ZstdPatchError::MissingFrameContentSize
        | ZstdPatchError::TruncatedZstdFrame
        | ZstdPatchError::TrailingFrameData { .. } => DeltaFallbackReason::ZstdDecompressFailed {
            detail: err.to_string(),
        },
        other => DeltaFallbackReason::CorruptDeltaHeader {
            detail: other.to_string(),
        },
    }
}

fn slices_overlap_in_memory(left: &[u8], right: &[u8]) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    let left_range = left.as_ptr_range();
    let right_range = right.as_ptr_range();
    left_range.start < right_range.end && right_range.start < left_range.end
}

fn map_zstd_compress_err(code: usize) -> ZstdPatchError {
    ZstdPatchError::ZstdCompressFailed {
        detail: zstd_safe::get_error_name(code).to_string(),
    }
}

fn map_zstd_decompress_err(code: usize) -> ZstdPatchError {
    ZstdPatchError::ZstdDecompressFailed {
        detail: zstd_safe::get_error_name(code).to_string(),
    }
}

// ---------------------------------------------------------------------------
// JSON serialization / deserialization for BaseRelativeManifestV2
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeltaHeaderJson {
    magic: String,
    version: u8,
    compression_level: i32,
    base_digest: String,
    target_digest: String,
    base_size: u64,
    target_size: u64,
    payload_len: u64,
    payload_blake3: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum BlobStrategyJson {
    ZstdPatchRange {
        pack_rel_path: String,
        byte_offset: u64,
        byte_len: u64,
        delta_header: DeltaHeaderJson,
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

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum FallbackSourceJson {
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

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BlobEntryJson {
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_digest: Option<String>,
    target_digest: String,
    target_size: u64,
    strategy: BlobStrategyJson,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback: Option<FallbackSourceJson>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestV2Json {
    schema: String,
    base_manifest_digest: String,
    target_manifest_digest: String,
    elided_unchanged_paths: Vec<String>,
    changed_blobs: Vec<BlobEntryJson>,
}

/// Serialize a [`BaseRelativeManifestV2`] to canonical compact JSON after
/// validating it against `limits`.
pub fn serialize_base_relative_manifest_v2_json(
    manifest: &BaseRelativeManifestV2,
    limits: &StaticHttpFetchLimits,
) -> Result<String, ZstdPatchError> {
    manifest.validate(limits)?;
    let wire = manifest_to_json_dto(manifest)?;
    Ok(serde_json::to_string(&wire)?)
}

/// Serialize a [`BaseRelativeManifestV2`] to pretty-printed JSON after
/// validating it against `limits`.
pub fn serialize_base_relative_manifest_v2_json_pretty(
    manifest: &BaseRelativeManifestV2,
    limits: &StaticHttpFetchLimits,
) -> Result<String, ZstdPatchError> {
    manifest.validate(limits)?;
    let wire = manifest_to_json_dto(manifest)?;
    Ok(serde_json::to_string_pretty(&wire)?)
}

/// Deserialize a [`BaseRelativeManifestV2`] from JSON and strictly validate
/// schema, hex digests, headers, paths, and limits.
pub fn deserialize_base_relative_manifest_v2_json(
    json: &str,
    limits: &StaticHttpFetchLimits,
) -> Result<BaseRelativeManifestV2, ZstdPatchError> {
    limits.validate()?;
    let wire: ManifestV2Json = serde_json::from_str(json)?;
    let manifest = manifest_from_json_dto(wire, limits)?;
    manifest.validate(limits)?;
    Ok(manifest)
}

fn format_digest_32(digest: [u8; 32]) -> String {
    format_delta_digest_hex(&crunch_delta_core::DeltaDigest(digest))
}

fn parse_digest_32(field: &'static str, hex: &str) -> Result<[u8; 32], ZstdPatchError> {
    parse_delta_digest_hex(hex).map(|d| d.0).map_err(|err| ZstdPatchError::InvalidManifestJsonField {
        field,
        detail: err.to_string(),
    })
}

fn manifest_to_json_dto(manifest: &BaseRelativeManifestV2) -> Result<ManifestV2Json, ZstdPatchError> {
    let mut changed_blobs = Vec::with_capacity(manifest.changed_blobs.len());
    for entry in &manifest.changed_blobs {
        let strategy = match &entry.strategy {
            StaticHttpBlobStrategy::ZstdPatchRange {
                pack_rel_path,
                byte_offset,
                byte_len,
                delta_header,
            } => {
                let magic = String::from_utf8(delta_header.magic.to_vec()).map_err(|err| {
                    ZstdPatchError::InvalidManifestJsonField {
                        field: "delta_header.magic",
                        detail: err.to_string(),
                    }
                })?;
                BlobStrategyJson::ZstdPatchRange {
                    pack_rel_path: pack_rel_path.clone(),
                    byte_offset: *byte_offset,
                    byte_len: *byte_len,
                    delta_header: DeltaHeaderJson {
                        magic,
                        version: delta_header.version,
                        compression_level: delta_header.compression_level,
                        base_digest: format_digest_32(delta_header.base_digest),
                        target_digest: format_digest_32(delta_header.target_digest),
                        base_size: delta_header.base_size,
                        target_size: delta_header.target_size,
                        payload_len: delta_header.payload_len,
                        payload_blake3: format_digest_32(delta_header.payload_blake3),
                    },
                }
            }
            StaticHttpBlobStrategy::ChunkPackRange {
                pack_rel_path,
                byte_offset,
                byte_len,
            } => BlobStrategyJson::ChunkPackRange {
                pack_rel_path: pack_rel_path.clone(),
                byte_offset: *byte_offset,
                byte_len: *byte_len,
            },
            StaticHttpBlobStrategy::FullNarFallback { nar_rel_path, nar_size } => BlobStrategyJson::FullNarFallback {
                nar_rel_path: nar_rel_path.clone(),
                nar_size: *nar_size,
            },
        };

        let fallback = entry.fallback.as_ref().map(|fb| match fb {
            StaticHttpFallbackSource::ChunkPackRange {
                pack_rel_path,
                byte_offset,
                byte_len,
            } => FallbackSourceJson::ChunkPackRange {
                pack_rel_path: pack_rel_path.clone(),
                byte_offset: *byte_offset,
                byte_len: *byte_len,
            },
            StaticHttpFallbackSource::FullNar { nar_rel_path, nar_size } => FallbackSourceJson::FullNar {
                nar_rel_path: nar_rel_path.clone(),
                nar_size: *nar_size,
            },
        });

        changed_blobs.push(BlobEntryJson {
            path: entry.path.clone(),
            base_digest: entry.base_digest.map(format_digest_32),
            target_digest: format_digest_32(entry.target_digest),
            target_size: entry.target_size,
            strategy,
            fallback,
        });
    }

    Ok(ManifestV2Json {
        schema: manifest.schema.clone(),
        base_manifest_digest: format_digest_32(manifest.base_manifest_digest),
        target_manifest_digest: format_digest_32(manifest.target_manifest_digest),
        elided_unchanged_paths: manifest.elided_unchanged_paths.iter().cloned().collect(),
        changed_blobs,
    })
}

fn manifest_from_json_dto(
    wire: ManifestV2Json,
    limits: &StaticHttpFetchLimits,
) -> Result<BaseRelativeManifestV2, ZstdPatchError> {
    let base_manifest_digest = parse_digest_32("base_manifest_digest", &wire.base_manifest_digest)?;
    let target_manifest_digest = parse_digest_32("target_manifest_digest", &wire.target_manifest_digest)?;

    let mut elided_unchanged_paths = BTreeSet::new();
    for path in wire.elided_unchanged_paths {
        if !elided_unchanged_paths.insert(path.clone()) {
            return Err(ZstdPatchError::InvalidManifestJsonField {
                field: "elided_unchanged_paths",
                detail: format!("duplicate elided path '{path}'"),
            });
        }
    }

    let mut changed_blobs = Vec::with_capacity(wire.changed_blobs.len());
    for entry in wire.changed_blobs {
        let base_digest = match entry.base_digest {
            Some(ref hex) => Some(parse_digest_32("changed_blobs.base_digest", hex)?),
            None => None,
        };
        let target_digest = parse_digest_32("changed_blobs.target_digest", &entry.target_digest)?;
        let strategy = match entry.strategy {
            BlobStrategyJson::ZstdPatchRange {
                pack_rel_path,
                byte_offset,
                byte_len,
                delta_header,
            } => {
                let magic_bytes = delta_header.magic.as_bytes();
                let magic: [u8; 8] = magic_bytes.try_into().map_err(|_| ZstdPatchError::InvalidManifestJsonField {
                    field: "delta_header.magic",
                    detail: format!("expected 8 ASCII bytes, got {} bytes", magic_bytes.len()),
                })?;
                let header = ZstdPatchDeltaHeader {
                    magic,
                    version: delta_header.version,
                    compression_level: delta_header.compression_level,
                    base_digest: parse_digest_32("delta_header.base_digest", &delta_header.base_digest)?,
                    target_digest: parse_digest_32("delta_header.target_digest", &delta_header.target_digest)?,
                    base_size: delta_header.base_size,
                    target_size: delta_header.target_size,
                    payload_len: delta_header.payload_len,
                    payload_blake3: parse_digest_32("delta_header.payload_blake3", &delta_header.payload_blake3)?,
                };
                header.validate(&limits.patch_limits)?;
                StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path,
                    byte_offset,
                    byte_len,
                    delta_header: header,
                }
            }
            BlobStrategyJson::ChunkPackRange {
                pack_rel_path,
                byte_offset,
                byte_len,
            } => StaticHttpBlobStrategy::ChunkPackRange {
                pack_rel_path,
                byte_offset,
                byte_len,
            },
            BlobStrategyJson::FullNarFallback { nar_rel_path, nar_size } => {
                StaticHttpBlobStrategy::FullNarFallback { nar_rel_path, nar_size }
            }
        };

        let fallback = entry.fallback.map(|fb| match fb {
            FallbackSourceJson::ChunkPackRange {
                pack_rel_path,
                byte_offset,
                byte_len,
            } => StaticHttpFallbackSource::ChunkPackRange {
                pack_rel_path,
                byte_offset,
                byte_len,
            },
            FallbackSourceJson::FullNar { nar_rel_path, nar_size } => {
                StaticHttpFallbackSource::FullNar { nar_rel_path, nar_size }
            }
        });

        changed_blobs.push(BaseRelativeBlobEntry {
            path: entry.path,
            base_digest,
            target_digest,
            target_size: entry.target_size,
            strategy,
            fallback,
        });
    }

    Ok(BaseRelativeManifestV2 {
        schema: wire.schema,
        base_manifest_digest,
        target_manifest_digest,
        elided_unchanged_paths,
        changed_blobs,
    })
}
