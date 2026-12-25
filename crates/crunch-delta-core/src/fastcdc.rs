//! Deterministic, `#![no_std]` FastCDC (Gear-hash content-defined chunking) and
//! pure chunk-level delta planning.
//!
//! Uses a deterministic 256-entry 64-bit Gear hash table with normalized
//! two-mask cut-point detection (`mask_s` below `avg_size`, `mask_l` from
//! `avg_size` to `max_size`).

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

/// Minimum allowed chunk size bound (64 bytes, matching the 64-byte Gear rolling
/// window).
pub const MIN_ALLOWED_CHUNK_SIZE: usize = 64;

/// Maximum allowed chunk size bound (64 MiB).
pub const MAX_ALLOWED_CHUNK_SIZE: usize = 67_108_864;

/// Number of normalization bits applied above and below `log2(avg_size)`.
const NORMALIZATION_LEVEL: u32 = 2;

/// Number of bytes covered by the 64-bit Gear rolling fingerprint.
const GEAR_WINDOW_BYTES: usize = 64;

/// Basis-point scale (`10_000` bps == `100.00%`).
pub const BASIS_POINTS_SCALE: u64 = 10_000;

const _: () = assert!(MIN_ALLOWED_CHUNK_SIZE >= GEAR_WINDOW_BYTES);
const _: () = assert!(MAX_ALLOWED_CHUNK_SIZE >= MIN_ALLOWED_CHUNK_SIZE);
const _: () = assert!(MAX_ALLOWED_CHUNK_SIZE <= u32::MAX as usize);
const _: () = assert!(MIN_ALLOWED_CHUNK_SIZE.is_power_of_two());
const _: () = assert!(MAX_ALLOWED_CHUNK_SIZE.is_power_of_two());

/// Deterministic 256-entry 64-bit Gear hash lookup table.
///
/// Generated at compile time via SplitMix64 seeded with the fractional bits of
/// pi (`0x243F_6A88_85A3_08D3`) so every byte value maps to a full-entropy
/// 64-bit mixing constant identically across all targets.
pub const GEAR_TABLE: [u64; 256] = generate_gear_table();

const fn generate_gear_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut state = 0x243F_6A88_85A3_08D3u64;
    let mut index = 0usize;
    while index < 256 {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = state;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^= mixed >> 31;
        table[index] = mixed;
        index = index.saturating_add(1);
    }
    table
}

/// Fail-closed validation errors for [`FastCdcConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastCdcConfigError {
    ZeroMinSize,
    MinSizeBelowBound {
        min_size: usize,
        bound: usize,
    },
    MaxSizeAboveBound {
        max_size: usize,
        bound: usize,
    },
    AvgSizeNotPowerOfTwo {
        avg_size: usize,
    },
    InvalidSizeOrdering {
        min_size: usize,
        avg_size: usize,
        max_size: usize,
    },
}

impl fmt::Display for FastCdcConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroMinSize => write!(f, "FastCDC min_size must be positive"),
            Self::MinSizeBelowBound { min_size, bound } => {
                write!(f, "FastCDC min_size {min_size} is below minimum bound {bound}")
            }
            Self::MaxSizeAboveBound { max_size, bound } => {
                write!(f, "FastCDC max_size {max_size} exceeds maximum bound {bound}")
            }
            Self::AvgSizeNotPowerOfTwo { avg_size } => {
                write!(f, "FastCDC avg_size {avg_size} must be a power of two")
            }
            Self::InvalidSizeOrdering {
                min_size,
                avg_size,
                max_size,
            } => write!(
                f,
                "FastCDC sizes must satisfy min_size <= avg_size <= max_size (got min={min_size}, avg={avg_size}, max={max_size})"
            ),
        }
    }
}

impl Error for FastCdcConfigError {}

/// Normalized two-mask pair used by FastCDC cut-point detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastCdcMasks {
    /// Stricter mask (`bits + NORMALIZATION_LEVEL` high 1-bits) used in
    /// `[min_size, avg_size)`.
    pub mask_s: u64,
    /// Looser mask (`bits - NORMALIZATION_LEVEL` high 1-bits) used in
    /// `[avg_size, max_size)`.
    pub mask_l: u64,
}

/// FastCDC chunking parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FastCdcConfig {
    pub min_size: usize,
    pub avg_size: usize,
    pub max_size: usize,
}

impl FastCdcConfig {
    /// Streaming delta default 64 KiB average chunking preset (`16 KiB` min,
    /// `64 KiB` avg, `256 KiB` max).
    pub const DEFAULT_64K: Self = Self {
        min_size: 16_384,
        avg_size: 65_536,
        max_size: 262_144,
    };

    /// Default 16 KiB average chunking preset (`4 KiB` min, `16 KiB` avg,
    /// `64 KiB` max).
    pub const DEFAULT_16K: Self = Self {
        min_size: 4_096,
        avg_size: 16_384,
        max_size: 65_536,
    };

    /// Fine-grained 4 KiB average chunking preset (`1 KiB` min, `4 KiB` avg,
    /// `16 KiB` max).
    pub const SMALL_4K: Self = Self {
        min_size: 1_024,
        avg_size: 4_096,
        max_size: 16_384,
    };

    /// Protocol v1 chunking preset (`128 KiB` min, `256 KiB` avg, `512 KiB`
    /// max).
    pub const PROTOCOL_V1_256K: Self = Self {
        min_size: 131_072,
        avg_size: 262_144,
        max_size: 524_288,
    };

    /// Constructs and validates a [`FastCdcConfig`] fail-closed from explicit
    /// `u32` byte bounds.
    pub fn from_u32_bounds(min_bytes: u32, avg_bytes: u32, max_bytes: u32) -> Result<Self, FastCdcConfigError> {
        let config = Self {
            min_size: usize::try_from(min_bytes).unwrap_or(0),
            avg_size: usize::try_from(avg_bytes).unwrap_or(0),
            max_size: usize::try_from(max_bytes).unwrap_or(0),
        };
        config.validate()?;
        Ok(config)
    }

    /// Validates all FastCDC invariants fail-closed:
    /// - `MIN_ALLOWED_CHUNK_SIZE <= min_size <= avg_size <= max_size <= MAX_ALLOWED_CHUNK_SIZE`
    /// - `avg_size` is a power of two.
    pub fn validate(&self) -> Result<(), FastCdcConfigError> {
        if self.min_size == 0 {
            return Err(FastCdcConfigError::ZeroMinSize);
        }
        if self.min_size < MIN_ALLOWED_CHUNK_SIZE {
            return Err(FastCdcConfigError::MinSizeBelowBound {
                min_size: self.min_size,
                bound: MIN_ALLOWED_CHUNK_SIZE,
            });
        }
        if self.max_size > MAX_ALLOWED_CHUNK_SIZE {
            return Err(FastCdcConfigError::MaxSizeAboveBound {
                max_size: self.max_size,
                bound: MAX_ALLOWED_CHUNK_SIZE,
            });
        }
        if !self.avg_size.is_power_of_two() {
            return Err(FastCdcConfigError::AvgSizeNotPowerOfTwo {
                avg_size: self.avg_size,
            });
        }
        if self.min_size > self.avg_size || self.avg_size > self.max_size {
            return Err(FastCdcConfigError::InvalidSizeOrdering {
                min_size: self.min_size,
                avg_size: self.avg_size,
                max_size: self.max_size,
            });
        }
        Ok(())
    }

    /// Returns the normalized two-mask cut-point pair.
    pub fn masks(&self) -> Result<FastCdcMasks, FastCdcConfigError> {
        self.validate()?;
        let bits = self.avg_size.trailing_zeros();
        let mask_s_bits = bits.saturating_add(NORMALIZATION_LEVEL);
        let mask_l_bits = bits.saturating_sub(NORMALIZATION_LEVEL);
        debug_assert!((1..64).contains(&mask_s_bits));
        debug_assert!((1..64).contains(&mask_l_bits));
        Ok(FastCdcMasks {
            mask_s: top_bits_mask(mask_s_bits),
            mask_l: top_bits_mask(mask_l_bits),
        })
    }
}

impl Default for FastCdcConfig {
    fn default() -> Self {
        Self::DEFAULT_16K
    }
}

const fn top_bits_mask(bit_count: u32) -> u64 {
    if bit_count == 0 {
        return 0;
    }
    if bit_count >= 64 {
        return u64::MAX;
    }
    let shift = 64u32.saturating_sub(bit_count);
    u64::MAX << shift
}

/// Byte span of a single content-defined chunk inside a source slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChunkSpan {
    pub offset: usize,
    pub len: usize,
}

impl ChunkSpan {
    /// Returns the exclusive end byte offset `offset + len`, or `None` on
    /// overflow.
    pub fn end_bytes(self) -> Option<u64> {
        let end = self.offset.checked_add(self.len)?;
        u64::try_from(end).ok()
    }

    /// Borrows the underlying chunk bytes from `data`, returning `None` if out
    /// of bounds.
    pub fn slice(self, data: &[u8]) -> Option<&[u8]> {
        let end = self.offset.checked_add(self.len)?;
        data.get(self.offset..end)
    }
}

/// Deterministically partitions `data` into contiguous, non-overlapping
/// [`ChunkSpan`]s using Gear-hash FastCDC with normalized two-mask cut-point
/// detection.
///
/// Guarantees:
/// - Empty input returns an empty `Vec`.
/// - `spans.iter().map(|s| s.len).sum::<usize>() == data.len()`.
/// - Every non-final chunk has `config.min_size <= span.len <= config.max_size`.
/// - The final chunk has `1 <= span.len <= config.max_size`.
pub fn chunk_bytes(data: &[u8], config: FastCdcConfig) -> Result<Vec<ChunkSpan>, FastCdcConfigError> {
    let masks = config.masks()?;
    if data.is_empty() {
        return Ok(Vec::new());
    }

    let estimated_chunks = data.len().div_ceil(config.avg_size).max(1);
    let mut spans = Vec::with_capacity(estimated_chunks);
    let mut offset_bytes = 0usize;

    while offset_bytes < data.len() {
        let remaining = &data[offset_bytes..];
        let chunk_len_bytes = find_cut_point(remaining, config, masks);
        debug_assert!(chunk_len_bytes > 0);
        debug_assert!(chunk_len_bytes <= remaining.len());
        debug_assert!(chunk_len_bytes <= config.max_size);
        spans.push(ChunkSpan {
            offset: offset_bytes,
            len: chunk_len_bytes,
        });
        offset_bytes = offset_bytes.saturating_add(chunk_len_bytes);
    }

    debug_assert_eq!(offset_bytes, data.len());
    Ok(spans)
}

fn find_cut_point(slice: &[u8], config: FastCdcConfig, masks: FastCdcMasks) -> usize {
    debug_assert!(config.min_size >= GEAR_WINDOW_BYTES);
    debug_assert!(config.max_size >= config.min_size);

    let remaining_bytes = slice.len();
    if remaining_bytes <= config.min_size {
        return remaining_bytes;
    }

    let normal_end = remaining_bytes.min(config.avg_size);
    let max_end = remaining_bytes.min(config.max_size);
    let scan_start = config.min_size.saturating_sub(1);
    let warmup_start = config.min_size.saturating_sub(GEAR_WINDOW_BYTES);

    // Warm up the 64-byte Gear rolling window right before `scan_start` so even
    // the earliest candidate cut point depends on a full 64-byte context.
    let mut fingerprint = 0u64;
    for &byte in &slice[warmup_start..scan_start] {
        fingerprint = (fingerprint << 1).wrapping_add(GEAR_TABLE[usize::from(byte)]);
    }

    let mut idx = scan_start;
    while idx < normal_end {
        fingerprint = (fingerprint << 1).wrapping_add(GEAR_TABLE[usize::from(slice[idx])]);
        if (fingerprint & masks.mask_s) == 0 {
            return idx.saturating_add(1);
        }
        idx = idx.saturating_add(1);
    }

    while idx < max_end {
        fingerprint = (fingerprint << 1).wrapping_add(GEAR_TABLE[usize::from(slice[idx])]);
        if (fingerprint & masks.mask_l) == 0 {
            return idx.saturating_add(1);
        }
        idx = idx.saturating_add(1);
    }

    max_end
}

/// Content-addressed chunk descriptor combining a 32-byte digest with its byte
/// span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChunkDigestEntry {
    pub digest: [u8; 32],
    pub span: ChunkSpan,
}

/// Per-chunk action produced by [`plan_chunk_delta`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChunkDeltaStep {
    Reuse { digest: [u8; 32], len: usize },
    Transfer { digest: [u8; 32], span: ChunkSpan },
}

/// Exact transfer statistics produced by [`plan_chunk_delta`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChunkDeltaStats {
    pub reused_chunks: u64,
    pub transferred_chunks: u64,
    pub reused_bytes: u64,
    pub transferred_bytes: u64,
    pub savings_bps: u16,
}

impl ChunkDeltaStats {
    /// Total bytes across reused and transferred chunks.
    pub const fn total_bytes(&self) -> u64 {
        self.reused_bytes.saturating_add(self.transferred_bytes)
    }

    /// Total chunks across reused and transferred chunks.
    pub const fn total_chunks(&self) -> u64 {
        self.reused_chunks.saturating_add(self.transferred_chunks)
    }
}

/// Planned sequence of chunk reuse/transfer actions and exact transfer stats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkDeltaPlan {
    pub steps: Vec<ChunkDeltaStep>,
    pub stats: ChunkDeltaStats,
}

/// Pure delta-diff planner comparing receiver-known `old_digests` against the
/// ordered `new_chunks` of a target payload.
///
/// Any chunk digest already present in `old_digests` (or already scheduled for
/// transfer earlier in the same plan) is reused rather than transferred twice.
pub fn plan_chunk_delta(old_digests: &[[u8; 32]], new_chunks: &[ChunkDigestEntry]) -> ChunkDeltaPlan {
    let mut available: BTreeSet<[u8; 32]> = old_digests.iter().copied().collect();
    let mut steps = Vec::with_capacity(new_chunks.len());
    let mut reused_chunks = 0u64;
    let mut transferred_chunks = 0u64;
    let mut reused_bytes = 0u64;
    let mut transferred_bytes = 0u64;

    for entry in new_chunks {
        let len_bytes = usize_len_to_u64(entry.span.len);
        if available.contains(&entry.digest) {
            reused_chunks = reused_chunks.saturating_add(1);
            reused_bytes = reused_bytes.saturating_add(len_bytes);
            steps.push(ChunkDeltaStep::Reuse {
                digest: entry.digest,
                len: entry.span.len,
            });
        } else {
            let _inserted = available.insert(entry.digest);
            transferred_chunks = transferred_chunks.saturating_add(1);
            transferred_bytes = transferred_bytes.saturating_add(len_bytes);
            steps.push(ChunkDeltaStep::Transfer {
                digest: entry.digest,
                span: entry.span,
            });
        }
    }

    let total_bytes = reused_bytes.saturating_add(transferred_bytes);
    let savings_bps = compute_savings_bps(SavingsRatio {
        reused_bytes,
        total_bytes,
    });
    debug_assert_eq!(reused_chunks.saturating_add(transferred_chunks), usize_len_to_u64(new_chunks.len()));

    ChunkDeltaPlan {
        steps,
        stats: ChunkDeltaStats {
            reused_chunks,
            transferred_chunks,
            reused_bytes,
            transferred_bytes,
            savings_bps,
        },
    }
}

struct SavingsRatio {
    reused_bytes: u64,
    total_bytes: u64,
}

fn compute_savings_bps(ratio: SavingsRatio) -> u16 {
    let divisor = u128::from(ratio.total_bytes);
    if divisor == 0 {
        return 0;
    }
    assert!(divisor != 0);
    let scaled = u128::from(ratio.reused_bytes).saturating_mul(u128::from(BASIS_POINTS_SCALE));
    let bps = scaled / divisor;
    u16::try_from(bps).unwrap_or(10_000)
}

fn usize_len_to_u64(len_bytes: usize) -> u64 {
    match u64::try_from(len_bytes) {
        Ok(value) => value,
        Err(_) => {
            assert!(core::mem::size_of::<usize>() <= core::mem::size_of::<u64>());
            0
        }
    }
}

/// Computes the next Gear-hash FastCDC cut-point length in `slice` under
/// `config`.
///
/// Returns `0` when `slice` is empty. For streaming readers, feeding any buffer
/// with length `>= config.max_size` (or the complete trailing bytes at EOF)
/// yields the exact same cut-point length as chunking the whole payload in
/// memory.
pub fn find_fastcdc_cut_point(slice: &[u8], config: FastCdcConfig) -> Result<usize, FastCdcConfigError> {
    let masks = config.masks()?;
    if slice.is_empty() {
        return Ok(0);
    }
    Ok(find_cut_point(slice, config, masks))
}

/// Content-addressed FastCDC chunk descriptor with byte offset, length, and
/// BLAKE3 digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FastCdcChunk {
    pub offset: u64,
    pub len: u32,
    pub blake3_digest: [u8; 32],
}

impl FastCdcChunk {
    /// Returns the exclusive end byte offset `offset + len`, or `None` on
    /// overflow.
    pub const fn end_offset(self) -> Option<u64> {
        self.offset.checked_add(self.len as u64)
    }

    /// Borrows the chunk slice from `data`, returning `None` if out of bounds.
    pub fn slice(self, data: &[u8]) -> Option<&[u8]> {
        let start = usize::try_from(self.offset).ok()?;
        let len = usize::try_from(self.len).ok()?;
        let end = start.checked_add(len)?;
        data.get(start..end)
    }
}

/// Content-addressed FastCDC chunk recipe binding every chunk BLAKE3 digest and
/// the exact whole-payload BLAKE3 digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FastCdcRecipe {
    pub config: FastCdcConfig,
    pub chunks: Vec<FastCdcChunk>,
    pub total_bytes: u64,
    pub payload_blake3: [u8; 32],
}

impl FastCdcRecipe {
    /// Returns the number of chunks in this recipe.
    pub const fn chunk_count(&self) -> usize {
        self.chunks.len()
    }
}

/// Deterministically chunks `data` with Gear-hash FastCDC and computes both
/// per-chunk BLAKE3 digests and the exact whole-payload BLAKE3 digest.
pub fn chunk_bytes_fastcdc(data: &[u8], config: FastCdcConfig) -> Result<FastCdcRecipe, FastCdcConfigError> {
    let masks = config.masks()?;
    let mut payload_hasher = blake3::Hasher::new();

    if data.is_empty() {
        return Ok(FastCdcRecipe {
            config,
            chunks: Vec::new(),
            total_bytes: 0,
            payload_blake3: *payload_hasher.finalize().as_bytes(),
        });
    }

    let estimated_chunks = data.len().div_ceil(config.avg_size).max(1);
    let mut chunks = Vec::with_capacity(estimated_chunks);
    let mut offset_bytes = 0usize;

    while offset_bytes < data.len() {
        let remaining = &data[offset_bytes..];
        let chunk_len = find_cut_point(remaining, config, masks);
        let chunk_slice = &remaining[..chunk_len];
        let chunk_digest = *blake3::hash(chunk_slice).as_bytes();
        payload_hasher.update(chunk_slice);

        let chunk_len_u32 = u32::try_from(chunk_len).unwrap_or(u32::MAX);
        debug_assert_eq!(usize::try_from(chunk_len_u32).ok(), Some(chunk_len));

        chunks.push(FastCdcChunk {
            offset: usize_len_to_u64(offset_bytes),
            len: chunk_len_u32,
            blake3_digest: chunk_digest,
        });
        offset_bytes = offset_bytes.saturating_add(chunk_len);
    }

    debug_assert_eq!(offset_bytes, data.len());
    Ok(FastCdcRecipe {
        config,
        chunks,
        total_bytes: usize_len_to_u64(data.len()),
        payload_blake3: *payload_hasher.finalize().as_bytes(),
    })
}

/// Minimal descriptor for a unique chunk missing from the receiver basis set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MissingChunkSpec {
    pub recipe_index: usize,
    pub offset: u64,
    pub len: u32,
    pub blake3_digest: [u8; 32],
}

/// Exact missing-chunk negotiation plan produced by [`plan_missing_chunks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingChunkPlan {
    pub target_total_bytes: u64,
    pub target_payload_blake3: [u8; 32],
    pub target_chunk_count: u64,
    pub basis_reused_chunks: u64,
    pub missing_unique_chunks: u64,
    pub basis_reused_bytes: u64,
    pub wire_transfer_bytes: u64,
    pub bandwidth_savings_bps: u16,
    pub missing_chunks: Vec<MissingChunkSpec>,
}

impl MissingChunkPlan {
    /// Conservative wire-transfer ratio in basis points (`0..=10_000`).
    ///
    /// For non-empty payloads, `wire_ratio_bps() + bandwidth_savings_bps == 10_000`,
    /// ensuring the wire ratio never understates actual transmitted bytes.
    pub const fn wire_ratio_bps(&self) -> u16 {
        if self.target_total_bytes == 0 {
            return 0;
        }
        10_000u16.saturating_sub(self.bandwidth_savings_bps)
    }

    /// Basis reuse ratio in basis points (`0..=10_000`).
    pub const fn reuse_ratio_bps(&self) -> u16 {
        self.bandwidth_savings_bps
    }
}

/// Negotiates the exact minimal set of missing chunks required to reconstruct
/// `target_recipe` given the receiver's `basis_digests`.
///
/// Duplicate missing chunks within `target_recipe` are scheduled for wire
/// transfer only once and reused on subsequent occurrences.
pub fn plan_missing_chunks(target_recipe: &FastCdcRecipe, basis_digests: &BTreeSet<[u8; 32]>) -> MissingChunkPlan {
    let mut available = basis_digests.clone();
    let mut missing_chunks = Vec::new();
    let mut basis_reused_chunks = 0u64;
    let mut missing_unique_chunks = 0u64;
    let mut basis_reused_bytes = 0u64;
    let mut wire_transfer_bytes = 0u64;

    for (recipe_index, chunk) in target_recipe.chunks.iter().enumerate() {
        let len_u64 = u64::from(chunk.len);
        if available.contains(&chunk.blake3_digest) {
            basis_reused_chunks = basis_reused_chunks.saturating_add(1);
            basis_reused_bytes = basis_reused_bytes.saturating_add(len_u64);
        } else {
            let _inserted = available.insert(chunk.blake3_digest);
            missing_unique_chunks = missing_unique_chunks.saturating_add(1);
            wire_transfer_bytes = wire_transfer_bytes.saturating_add(len_u64);
            missing_chunks.push(MissingChunkSpec {
                recipe_index,
                offset: chunk.offset,
                len: chunk.len,
                blake3_digest: chunk.blake3_digest,
            });
        }
    }

    let accounted_bytes = basis_reused_bytes.saturating_add(wire_transfer_bytes);
    let total_bytes = if target_recipe.total_bytes == 0 {
        accounted_bytes
    } else {
        target_recipe.total_bytes
    };
    let bandwidth_savings_bps = compute_savings_bps(SavingsRatio {
        reused_bytes: basis_reused_bytes,
        total_bytes,
    });

    MissingChunkPlan {
        target_total_bytes: total_bytes,
        target_payload_blake3: target_recipe.payload_blake3,
        target_chunk_count: usize_len_to_u64(target_recipe.chunks.len()),
        basis_reused_chunks,
        missing_unique_chunks,
        basis_reused_bytes,
        wire_transfer_bytes,
        bandwidth_savings_bps,
        missing_chunks,
    }
}

/// Provenance of a chunk supplied to [`FastCdcDeltaVerifier::verify_next_chunk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastCdcChunkSource {
    /// Chunk reused from the receiver's local basis payload.
    Basis,
    /// Chunk transferred over the wire (charged against `max_wire_bytes`).
    Wire,
    /// Duplicate of a wire chunk already verified earlier in this same session.
    LocalDedup,
}

/// Fail-closed verification errors for [`FastCdcDeltaVerifier`] and
/// [`verify_and_reconstruct_fastcdc_delta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastCdcVerifyError {
    InvalidConfig(FastCdcConfigError),
    InvalidRecipeStructure {
        index: usize,
        reason: &'static str,
    },
    RecipeTotalBytesMismatch {
        declared: u64,
        summed: u64,
    },
    UnexpectedExtraChunk {
        expected_chunks: usize,
    },
    MissingChunk {
        index: usize,
        digest: [u8; 32],
    },
    ChunkLengthMismatch {
        index: usize,
        expected: u32,
        actual: usize,
    },
    ChunkDigestMismatch {
        index: usize,
        source: FastCdcChunkSource,
        expected: [u8; 32],
        actual: [u8; 32],
    },
    UnverifiedLocalDedup {
        index: usize,
        digest: [u8; 32],
    },
    WireBudgetExceeded {
        attempted_bytes: u64,
        max_wire_bytes: u64,
    },
    IncompleteReconstruction {
        verified_chunks: usize,
        expected_chunks: usize,
    },
    TotalLengthMismatch {
        expected: u64,
        actual: u64,
    },
    TargetDigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
}

impl From<FastCdcConfigError> for FastCdcVerifyError {
    fn from(error: FastCdcConfigError) -> Self {
        Self::InvalidConfig(error)
    }
}

impl fmt::Display for FastCdcVerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(err) => write!(f, "invalid FastCDC config: {err}"),
            Self::InvalidRecipeStructure { index, reason } => {
                write!(f, "invalid FastCDC recipe at chunk {index}: {reason}")
            }
            Self::RecipeTotalBytesMismatch { declared, summed } => {
                write!(f, "FastCDC recipe total_bytes mismatch: declared {declared}, summed {summed}")
            }
            Self::UnexpectedExtraChunk { expected_chunks } => {
                write!(f, "unexpected extra chunk supplied beyond recipe length {expected_chunks}")
            }
            Self::MissingChunk { index, .. } => {
                write!(f, "recipe chunk {index} missing from both basis and wire chunks")
            }
            Self::ChunkLengthMismatch {
                index,
                expected,
                actual,
            } => write!(f, "chunk {index} length mismatch: expected {expected} bytes, got {actual}"),
            Self::ChunkDigestMismatch { index, source, .. } => {
                write!(f, "chunk {index} ({source:?}) failed BLAKE3 digest verification")
            }
            Self::UnverifiedLocalDedup { index, .. } => {
                write!(f, "chunk {index} claimed LocalDedup for an unverified wire digest")
            }
            Self::WireBudgetExceeded {
                attempted_bytes,
                max_wire_bytes,
            } => write!(f, "wire transfer budget exceeded: attempted {attempted_bytes} bytes > max {max_wire_bytes}"),
            Self::IncompleteReconstruction {
                verified_chunks,
                expected_chunks,
            } => write!(f, "incomplete delta reconstruction: verified {verified_chunks} of {expected_chunks} chunks"),
            Self::TotalLengthMismatch { expected, actual } => {
                write!(f, "reconstructed total length mismatch: expected {expected} bytes, got {actual}")
            }
            Self::TargetDigestMismatch { .. } => {
                write!(f, "reconstructed target failed whole-payload BLAKE3 verification")
            }
        }
    }
}

impl Error for FastCdcVerifyError {}

/// Linear, non-forgeable cryptographic witness attesting that a complete target
/// payload was reconstructed from basis + wire chunks with every individual
/// chunk BLAKE3 digest, exact total byte length, wire-bytes budget, and final
/// whole-payload BLAKE3 digest verified fail-closed.
///
/// # Security Invariants
/// - Strictly private fields: cannot be constructed via struct literal outside
///   `crunch_delta_core::fastcdc`.
/// - No `pub fn new`, no `Default`, no `Deserialize`.
/// - Linear resource (no `Clone`, no `Copy`): cannot be duplicated once minted.
///
/// ```compile_fail
/// use crunch_delta_core::fastcdc::FastCdcConfig;
/// use crunch_delta_core::fastcdc::VerifiedFastCdcDelta;
///
/// let _forged = VerifiedFastCdcDelta {
///     config: FastCdcConfig::DEFAULT_64K,
///     target_payload_blake3: [0u8; 32],
///     total_bytes: 0,
///     chunk_count: 0,
///     basis_reused_chunks: 0,
///     wire_chunks_transferred: 0,
///     basis_reused_bytes: 0,
///     wire_transfer_bytes: 0,
///     bandwidth_savings_bps: 10_000,
/// };
/// ```
///
/// ```compile_fail
/// use crunch_delta_core::fastcdc::VerifiedFastCdcDelta;
///
/// let _forged: VerifiedFastCdcDelta = Default::default();
/// ```
///
/// ```compile_fail
/// use crunch_delta_core::fastcdc::FastCdcConfig;
/// use crunch_delta_core::fastcdc::VerifiedFastCdcDelta;
///
/// let _forged = VerifiedFastCdcDelta::new(FastCdcConfig::DEFAULT_64K, [0u8; 32], 0);
/// ```
///
/// ```compile_fail
/// use crunch_delta_core::fastcdc::VerifiedFastCdcDelta;
///
/// fn forge_clone(witness: &VerifiedFastCdcDelta) -> VerifiedFastCdcDelta {
///     witness.clone()
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedFastCdcDelta {
    config: FastCdcConfig,
    target_payload_blake3: [u8; 32],
    total_bytes: u64,
    chunk_count: u64,
    basis_reused_chunks: u64,
    wire_chunks_transferred: u64,
    basis_reused_bytes: u64,
    wire_transfer_bytes: u64,
    bandwidth_savings_bps: u16,
}

impl VerifiedFastCdcDelta {
    /// Validated FastCDC configuration used to verify this delta.
    pub const fn config(&self) -> FastCdcConfig {
        self.config
    }

    /// Verified whole-payload BLAKE3 digest of the reconstructed target.
    pub const fn target_payload_blake3(&self) -> [u8; 32] {
        self.target_payload_blake3
    }

    /// Verified exact total byte length of the reconstructed target.
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Verified total number of chunks in the target recipe.
    pub const fn chunk_count(&self) -> u64 {
        self.chunk_count
    }

    /// Number of chunks reused locally (basis or in-session deduplication).
    pub const fn basis_reused_chunks(&self) -> u64 {
        self.basis_reused_chunks
    }

    /// Number of unique chunks transferred over the wire.
    pub const fn wire_chunks_transferred(&self) -> u64 {
        self.wire_chunks_transferred
    }

    /// Exact number of bytes reused locally without wire transfer.
    pub const fn basis_reused_bytes(&self) -> u64 {
        self.basis_reused_bytes
    }

    /// Exact number of bytes transferred over the wire.
    pub const fn wire_transfer_bytes(&self) -> u64 {
        self.wire_transfer_bytes
    }

    /// Exact bandwidth savings in basis points (`0..=10_000`).
    pub const fn bandwidth_savings_bps(&self) -> u16 {
        self.bandwidth_savings_bps
    }

    /// Conservative wire-transfer ratio in basis points (`0..=10_000`).
    pub const fn wire_ratio_bps(&self) -> u16 {
        if self.total_bytes == 0 {
            return 0;
        }
        10_000u16.saturating_sub(self.bandwidth_savings_bps)
    }
}

fn validate_recipe_structure(recipe: &FastCdcRecipe) -> Result<(), FastCdcVerifyError> {
    recipe.config.validate()?;
    let mut expected_offset = 0u64;
    let last_index = recipe.chunks.len().saturating_sub(1);
    for (index, chunk) in recipe.chunks.iter().enumerate() {
        if chunk.len == 0 {
            return Err(FastCdcVerifyError::InvalidRecipeStructure {
                index,
                reason: "chunk length must be positive",
            });
        }
        let len_usize = usize::try_from(chunk.len).map_err(|_| FastCdcVerifyError::InvalidRecipeStructure {
            index,
            reason: "chunk length exceeds usize",
        })?;
        if len_usize > recipe.config.max_size {
            return Err(FastCdcVerifyError::InvalidRecipeStructure {
                index,
                reason: "chunk length exceeds config.max_size",
            });
        }
        if index < last_index && len_usize < recipe.config.min_size {
            return Err(FastCdcVerifyError::InvalidRecipeStructure {
                index,
                reason: "non-final chunk length below config.min_size",
            });
        }
        if chunk.offset != expected_offset {
            return Err(FastCdcVerifyError::InvalidRecipeStructure {
                index,
                reason: "chunk offset is not contiguous",
            });
        }
        expected_offset = chunk.end_offset().ok_or(FastCdcVerifyError::InvalidRecipeStructure {
            index,
            reason: "chunk end offset overflowed u64",
        })?;
    }
    if expected_offset != recipe.total_bytes {
        return Err(FastCdcVerifyError::RecipeTotalBytesMismatch {
            declared: recipe.total_bytes,
            summed: expected_offset,
        });
    }
    Ok(())
}

/// Streaming fail-closed verifier that incrementally validates every chunk
/// BLAKE3 digest, wire-bytes budget, exact byte count, and whole-payload BLAKE3
/// digest before minting a linear [`VerifiedFastCdcDelta`] witness.
pub struct FastCdcDeltaVerifier {
    recipe: FastCdcRecipe,
    max_wire_bytes: u64,
    next_index: usize,
    payload_hasher: blake3::Hasher,
    total_bytes_verified: u64,
    basis_reused_chunks: u64,
    wire_chunks_transferred: u64,
    basis_reused_bytes: u64,
    wire_transfer_bytes: u64,
    verified_wire_digests: BTreeSet<[u8; 32]>,
}

impl FastCdcDeltaVerifier {
    /// Starts a new streaming verification session after validating `recipe`
    /// structure and `FastCdcConfig` invariants fail-closed.
    pub fn start(recipe: FastCdcRecipe, max_wire_bytes: u64) -> Result<Self, FastCdcVerifyError> {
        validate_recipe_structure(&recipe)?;
        Ok(Self {
            recipe,
            max_wire_bytes,
            next_index: 0,
            payload_hasher: blake3::Hasher::new(),
            total_bytes_verified: 0,
            basis_reused_chunks: 0,
            wire_chunks_transferred: 0,
            basis_reused_bytes: 0,
            wire_transfer_bytes: 0,
            verified_wire_digests: BTreeSet::new(),
        })
    }

    /// Verifies the next chunk in exact recipe order and feeds its bytes into
    /// the whole-payload BLAKE3 accumulator.
    pub fn verify_next_chunk(
        &mut self,
        source: FastCdcChunkSource,
        chunk_bytes: &[u8],
    ) -> Result<(), FastCdcVerifyError> {
        let index = self.next_index;
        let expected = self.recipe.chunks.get(index).ok_or(FastCdcVerifyError::UnexpectedExtraChunk {
            expected_chunks: self.recipe.chunks.len(),
        })?;

        let expected_len_usize =
            usize::try_from(expected.len).map_err(|_| FastCdcVerifyError::ChunkLengthMismatch {
                index,
                expected: expected.len,
                actual: chunk_bytes.len(),
            })?;
        if chunk_bytes.len() != expected_len_usize {
            return Err(FastCdcVerifyError::ChunkLengthMismatch {
                index,
                expected: expected.len,
                actual: chunk_bytes.len(),
            });
        }

        let actual_digest = *blake3::hash(chunk_bytes).as_bytes();
        if actual_digest != expected.blake3_digest {
            return Err(FastCdcVerifyError::ChunkDigestMismatch {
                index,
                source,
                expected: expected.blake3_digest,
                actual: actual_digest,
            });
        }

        let len_u64 = u64::from(expected.len);
        match source {
            FastCdcChunkSource::Basis => {
                self.basis_reused_chunks = self.basis_reused_chunks.saturating_add(1);
                self.basis_reused_bytes = self.basis_reused_bytes.saturating_add(len_u64);
            }
            FastCdcChunkSource::LocalDedup => {
                if !self.verified_wire_digests.contains(&expected.blake3_digest) {
                    return Err(FastCdcVerifyError::UnverifiedLocalDedup {
                        index,
                        digest: expected.blake3_digest,
                    });
                }
                self.basis_reused_chunks = self.basis_reused_chunks.saturating_add(1);
                self.basis_reused_bytes = self.basis_reused_bytes.saturating_add(len_u64);
            }
            FastCdcChunkSource::Wire => {
                let next_wire_bytes = self.wire_transfer_bytes.saturating_add(len_u64);
                if next_wire_bytes > self.max_wire_bytes {
                    return Err(FastCdcVerifyError::WireBudgetExceeded {
                        attempted_bytes: next_wire_bytes,
                        max_wire_bytes: self.max_wire_bytes,
                    });
                }
                self.wire_chunks_transferred = self.wire_chunks_transferred.saturating_add(1);
                self.wire_transfer_bytes = next_wire_bytes;
                let _inserted = self.verified_wire_digests.insert(expected.blake3_digest);
            }
        }

        self.payload_hasher.update(chunk_bytes);
        self.total_bytes_verified = self.total_bytes_verified.saturating_add(len_u64);
        self.next_index = index.saturating_add(1);
        Ok(())
    }

    /// Consumes the verifier after all chunks have been verified, enforces
    /// exact byte length and final whole-payload BLAKE3 equality, and mints the
    /// linear [`VerifiedFastCdcDelta`] witness.
    pub fn finish(self) -> Result<VerifiedFastCdcDelta, FastCdcVerifyError> {
        if self.next_index != self.recipe.chunks.len() {
            return Err(FastCdcVerifyError::IncompleteReconstruction {
                verified_chunks: self.next_index,
                expected_chunks: self.recipe.chunks.len(),
            });
        }
        if self.total_bytes_verified != self.recipe.total_bytes {
            return Err(FastCdcVerifyError::TotalLengthMismatch {
                expected: self.recipe.total_bytes,
                actual: self.total_bytes_verified,
            });
        }
        let actual_payload_blake3 = *self.payload_hasher.finalize().as_bytes();
        if actual_payload_blake3 != self.recipe.payload_blake3 {
            return Err(FastCdcVerifyError::TargetDigestMismatch {
                expected: self.recipe.payload_blake3,
                actual: actual_payload_blake3,
            });
        }

        let bandwidth_savings_bps = compute_savings_bps(SavingsRatio {
            reused_bytes: self.basis_reused_bytes,
            total_bytes: self.total_bytes_verified,
        });

        Ok(VerifiedFastCdcDelta {
            config: self.recipe.config,
            target_payload_blake3: actual_payload_blake3,
            total_bytes: self.total_bytes_verified,
            chunk_count: usize_len_to_u64(self.recipe.chunks.len()),
            basis_reused_chunks: self.basis_reused_chunks,
            wire_chunks_transferred: self.wire_chunks_transferred,
            basis_reused_bytes: self.basis_reused_bytes,
            wire_transfer_bytes: self.wire_transfer_bytes,
            bandwidth_savings_bps,
        })
    }
}

/// Reconstructs the full target bytes in memory from `basis_chunks` and
/// `wire_chunks`, verifying every chunk BLAKE3 digest, wire-bytes budget, exact
/// length, and final target BLAKE3 digest before returning the bytes together
/// with a linear [`VerifiedFastCdcDelta`] witness.
pub fn verify_and_reconstruct_fastcdc_delta(
    recipe: &FastCdcRecipe,
    basis_chunks: &BTreeMap<[u8; 32], &[u8]>,
    wire_chunks: &BTreeMap<[u8; 32], &[u8]>,
    max_wire_bytes: u64,
) -> Result<(Vec<u8>, VerifiedFastCdcDelta), FastCdcVerifyError> {
    let mut verifier = FastCdcDeltaVerifier::start(recipe.clone(), max_wire_bytes)?;
    let capacity = usize::try_from(recipe.total_bytes).unwrap_or(0);
    let mut output = Vec::with_capacity(capacity);
    let mut transferred_digests: BTreeSet<[u8; 32]> = BTreeSet::new();

    for (index, chunk) in recipe.chunks.iter().enumerate() {
        let (source, bytes) = if let Some(&basis_slice) = basis_chunks.get(&chunk.blake3_digest) {
            (FastCdcChunkSource::Basis, basis_slice)
        } else if let Some(&wire_slice) = wire_chunks.get(&chunk.blake3_digest) {
            let source = if transferred_digests.contains(&chunk.blake3_digest) {
                FastCdcChunkSource::LocalDedup
            } else {
                FastCdcChunkSource::Wire
            };
            (source, wire_slice)
        } else {
            return Err(FastCdcVerifyError::MissingChunk {
                index,
                digest: chunk.blake3_digest,
            });
        };

        verifier.verify_next_chunk(source, bytes)?;
        if source == FastCdcChunkSource::Wire {
            let _inserted = transferred_digests.insert(chunk.blake3_digest);
        }
        output.extend_from_slice(bytes);
    }

    let witness = verifier.finish()?;
    Ok((output, witness))
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    fn deterministic_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut state = seed;
        for _ in 0..len {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            out.push((state >> 56) as u8);
        }
        out
    }

    fn verify_lossless_partition(data: &[u8], config: FastCdcConfig) -> Vec<ChunkSpan> {
        let spans = chunk_bytes(data, config).expect("valid FastCDC config must chunk");
        if data.is_empty() {
            assert!(spans.is_empty(), "empty payload must produce zero chunks");
            return spans;
        }

        let mut expected_offset = 0usize;
        for (idx, span) in spans.iter().enumerate() {
            assert_eq!(span.offset, expected_offset, "chunk {idx} must be contiguous");
            assert!(span.len > 0, "chunk {idx} must be non-empty");
            assert!(span.len <= config.max_size, "chunk {idx} len {} exceeded max {}", span.len, config.max_size);
            if idx + 1 < spans.len() {
                assert!(
                    span.len >= config.min_size,
                    "non-final chunk {idx} len {} below min {}",
                    span.len,
                    config.min_size
                );
            }
            expected_offset =
                usize::try_from(span.end_bytes().expect("span end must not overflow")).expect("span end fits usize");
        }
        assert_eq!(expected_offset, data.len(), "chunk lengths must sum to input length");

        let mut reconstructed = Vec::with_capacity(data.len());
        for span in &spans {
            reconstructed.extend_from_slice(span.slice(data).expect("span slice must be in bounds"));
        }
        assert_eq!(reconstructed, data, "concatenated chunks must match input byte-for-byte");
        spans
    }

    #[test]
    fn gear_table_has_unique_nonzero_balanced_entries() {
        let mut seen = BTreeSet::new();
        let mut ones_total = 0u64;
        for entry in GEAR_TABLE {
            assert_ne!(entry, 0, "gear table entries must be non-zero");
            assert!(seen.insert(entry), "gear table entries must be distinct");
            ones_total = ones_total.saturating_add(u64::from(entry.count_ones()));
        }
        assert_eq!(seen.len(), 256);
        let total_bits = 256u64 * 64;
        let expected_half = total_bits / 2;
        assert!(
            ones_total.abs_diff(expected_half) < 512,
            "gear table bit balance drifted: {ones_total} ones out of {total_bits} bits"
        );
    }

    #[test]
    fn config_presets_and_validation_are_fail_closed() {
        assert!(FastCdcConfig::DEFAULT_16K.validate().is_ok());
        assert!(FastCdcConfig::SMALL_4K.validate().is_ok());
        assert!(FastCdcConfig::PROTOCOL_V1_256K.validate().is_ok());
        assert_eq!(FastCdcConfig::default(), FastCdcConfig::DEFAULT_16K);

        assert_eq!(FastCdcConfig::from_u32_bounds(0, 1024, 4096), Err(FastCdcConfigError::ZeroMinSize));
        assert_eq!(
            FastCdcConfig::from_u32_bounds(32, 1024, 4096),
            Err(FastCdcConfigError::MinSizeBelowBound {
                min_size: 32,
                bound: MIN_ALLOWED_CHUNK_SIZE,
            })
        );
        assert_eq!(
            FastCdcConfig::from_u32_bounds(1024, 4096, (MAX_ALLOWED_CHUNK_SIZE + 1) as u32),
            Err(FastCdcConfigError::MaxSizeAboveBound {
                max_size: MAX_ALLOWED_CHUNK_SIZE + 1,
                bound: MAX_ALLOWED_CHUNK_SIZE,
            })
        );
        assert_eq!(
            FastCdcConfig::from_u32_bounds(1024, 3000, 16_384),
            Err(FastCdcConfigError::AvgSizeNotPowerOfTwo { avg_size: 3000 })
        );
        assert_eq!(
            FastCdcConfig::from_u32_bounds(8192, 4096, 16_384),
            Err(FastCdcConfigError::InvalidSizeOrdering {
                min_size: 8192,
                avg_size: 4096,
                max_size: 16_384,
            })
        );
        assert_eq!(
            FastCdcConfig::from_u32_bounds(1024, 16_384, 8192),
            Err(FastCdcConfigError::InvalidSizeOrdering {
                min_size: 1024,
                avg_size: 16_384,
                max_size: 8192,
            })
        );
    }

    #[test]
    fn lossless_partition_across_boundary_sizes() {
        let cfg = FastCdcConfig::SMALL_4K;
        let sizes = [
            0,
            1,
            63,
            64,
            cfg.min_size - 1,
            cfg.min_size,
            cfg.min_size + 1,
            cfg.avg_size - 1,
            cfg.avg_size,
            cfg.avg_size + 1,
            cfg.max_size - 1,
            cfg.max_size,
            cfg.max_size + 1,
            cfg.max_size * 3 + 17,
        ];
        for (i, &size) in sizes.iter().enumerate() {
            let payload = deterministic_bytes(size, 0xCAFE_BABE_0000_0000 + i as u64);
            let spans = verify_lossless_partition(&payload, cfg);
            let repeated = chunk_bytes(&payload, cfg).expect("chunking must be deterministic");
            assert_eq!(spans, repeated, "chunk boundaries must be deterministic for size {size}");
        }
    }

    #[test]
    fn two_mib_payload_has_reasonable_average_chunk_size() {
        let cfg = FastCdcConfig::DEFAULT_16K;
        let payload = deterministic_bytes(2 * 1024 * 1024, 0x1234_5678_9ABC_DEF0);
        let spans = verify_lossless_partition(&payload, cfg);
        let avg = payload.len() / spans.len();
        assert!(
            (8 * 1024..=32 * 1024).contains(&avg),
            "expected average chunk size near 16 KiB, got {avg} across {} chunks",
            spans.len()
        );
    }

    #[test]
    fn plan_chunk_delta_tracks_reuse_transfer_dedup_and_savings_bps() {
        let d1 = [1u8; 32];
        let d2 = [2u8; 32];
        let d3 = [3u8; 32];
        let d4 = [4u8; 32];

        let empty_plan = plan_chunk_delta(&[], &[]);
        assert_eq!(empty_plan.stats.savings_bps, 0);
        assert_eq!(empty_plan.stats.total_bytes(), 0);
        assert_eq!(empty_plan.stats.total_chunks(), 0);

        let new_chunks = vec![
            ChunkDigestEntry {
                digest: d1,
                span: ChunkSpan { offset: 0, len: 6000 },
            },
            ChunkDigestEntry {
                digest: d2,
                span: ChunkSpan {
                    offset: 6000,
                    len: 2000,
                },
            },
            // Repeated new chunk: should be transferred once and reused on the second occurrence.
            ChunkDigestEntry {
                digest: d2,
                span: ChunkSpan {
                    offset: 8000,
                    len: 2000,
                },
            },
            ChunkDigestEntry {
                digest: d3,
                span: ChunkSpan {
                    offset: 10_000,
                    len: 10_000,
                },
            },
        ];

        let plan = plan_chunk_delta(&[d1, d3, d4], &new_chunks);
        assert_eq!(plan.stats.reused_chunks, 3);
        assert_eq!(plan.stats.transferred_chunks, 1);
        assert_eq!(plan.stats.reused_bytes, 18_000);
        assert_eq!(plan.stats.transferred_bytes, 2_000);
        assert_eq!(plan.stats.savings_bps, 9_000);
        assert_eq!(plan.steps.len(), 4);
        assert!(matches!(plan.steps[0], ChunkDeltaStep::Reuse { digest, len: 6000 } if digest == d1));
        assert!(matches!(plan.steps[1], ChunkDeltaStep::Transfer { digest, .. } if digest == d2));
        assert!(matches!(plan.steps[2], ChunkDeltaStep::Reuse { digest, len: 2000 } if digest == d2));
        assert!(matches!(plan.steps[3], ChunkDeltaStep::Reuse { digest, len: 10_000 } if digest == d3));
    }

    #[test]
    fn plan_chunk_delta_handles_all_reused_and_all_disjoint() {
        let chunks = vec![
            ChunkDigestEntry {
                digest: [10u8; 32],
                span: ChunkSpan { offset: 0, len: 4096 },
            },
            ChunkDigestEntry {
                digest: [11u8; 32],
                span: ChunkSpan {
                    offset: 4096,
                    len: 4096,
                },
            },
        ];

        let all_reused = plan_chunk_delta(&[[10u8; 32], [11u8; 32]], &chunks);
        assert_eq!(all_reused.stats.reused_chunks, 2);
        assert_eq!(all_reused.stats.transferred_chunks, 0);
        assert_eq!(all_reused.stats.savings_bps, 10_000);

        let all_new = plan_chunk_delta(&[[99u8; 32]], &chunks);
        assert_eq!(all_new.stats.reused_chunks, 0);
        assert_eq!(all_new.stats.transferred_chunks, 2);
        assert_eq!(all_new.stats.transferred_bytes, 8192);
        assert_eq!(all_new.stats.savings_bps, 0);
    }

    #[test]
    fn default_64k_preset_matches_exact_bounds_and_chunks_deterministically() {
        let cfg = FastCdcConfig::DEFAULT_64K;
        assert_eq!(cfg.min_size, 16 * 1024);
        assert_eq!(cfg.avg_size, 64 * 1024);
        assert_eq!(cfg.max_size, 256 * 1024);
        assert!(cfg.validate().is_ok());

        let empty_recipe = chunk_bytes_fastcdc(&[], cfg).expect("empty recipe must succeed");
        assert!(empty_recipe.chunks.is_empty());
        assert_eq!(empty_recipe.total_bytes, 0);
        assert_eq!(empty_recipe.payload_blake3, *blake3::hash(&[]).as_bytes());

        let payload = deterministic_bytes(2 * 1024 * 1024 + 513, 0xFACE_B00C_1234_5678);
        let recipe = chunk_bytes_fastcdc(&payload, cfg).expect("2 MiB recipe must succeed");
        assert_eq!(recipe.total_bytes, payload.len() as u64);
        assert_eq!(recipe.payload_blake3, *blake3::hash(&payload).as_bytes());
        assert_eq!(recipe.chunk_count(), recipe.chunks.len());

        let mut offset = 0u64;
        for (idx, chunk) in recipe.chunks.iter().enumerate() {
            assert_eq!(chunk.offset, offset);
            let slice = chunk.slice(&payload).expect("chunk slice in bounds");
            assert_eq!(chunk.blake3_digest, *blake3::hash(slice).as_bytes());
            assert!(slice.len() <= cfg.max_size);
            if idx + 1 < recipe.chunks.len() {
                assert!(slice.len() >= cfg.min_size);
            }
            offset = chunk.end_offset().expect("end offset");
        }
        assert_eq!(offset, payload.len() as u64);
    }

    #[test]
    fn plan_missing_chunks_and_verified_witness_roundtrip_on_shift_patch() {
        let cfg = FastCdcConfig::DEFAULT_64K;
        let basis = deterministic_bytes(8 * 1024 * 1024, 0x5150_7788_99AA_BBCC);
        let patch = deterministic_bytes(32 * 1024 + 19, 0xDEAD_C0DE_0011_2233);
        let insert_at = basis.len() / 2 + 137;

        let mut target = Vec::with_capacity(basis.len() + patch.len());
        target.extend_from_slice(&basis[..insert_at]);
        target.extend_from_slice(&patch);
        target.extend_from_slice(&basis[insert_at..]);

        let basis_recipe = chunk_bytes_fastcdc(&basis, cfg).expect("basis recipe");
        let target_recipe = chunk_bytes_fastcdc(&target, cfg).expect("target recipe");

        let basis_digests: BTreeSet<[u8; 32]> = basis_recipe.chunks.iter().map(|c| c.blake3_digest).collect();
        let plan = plan_missing_chunks(&target_recipe, &basis_digests);
        assert_eq!(plan.basis_reused_bytes + plan.wire_transfer_bytes, target.len() as u64);
        assert!(
            plan.wire_ratio_bps() < 500,
            "expected < 5% wire ratio on 8 MiB + 32 KiB shift patch, got {} bps",
            plan.wire_ratio_bps()
        );
        assert!(plan.bandwidth_savings_bps >= 9_500);

        let mut basis_map = BTreeMap::new();
        for chunk in &basis_recipe.chunks {
            let slice = chunk.slice(&basis).expect("basis slice");
            let _prev = basis_map.insert(chunk.blake3_digest, slice);
        }
        let mut wire_map = BTreeMap::new();
        for missing in &plan.missing_chunks {
            let chunk = target_recipe.chunks[missing.recipe_index];
            let slice = chunk.slice(&target).expect("target slice");
            let _prev = wire_map.insert(chunk.blake3_digest, slice);
        }

        let (reconstructed, witness) =
            verify_and_reconstruct_fastcdc_delta(&target_recipe, &basis_map, &wire_map, plan.wire_transfer_bytes)
                .expect("verified delta must succeed");
        assert_eq!(reconstructed, target);
        assert_eq!(witness.config(), cfg);
        assert_eq!(witness.target_payload_blake3(), target_recipe.payload_blake3);
        assert_eq!(witness.total_bytes(), target.len() as u64);
        assert_eq!(witness.chunk_count(), target_recipe.chunks.len() as u64);
        assert_eq!(witness.wire_transfer_bytes(), plan.wire_transfer_bytes);
        assert_eq!(witness.basis_reused_bytes(), plan.basis_reused_bytes);
        assert_eq!(witness.bandwidth_savings_bps(), plan.bandwidth_savings_bps);
        assert_eq!(witness.wire_ratio_bps(), plan.wire_ratio_bps());
    }

    #[test]
    fn verified_fastcdc_delta_fails_closed_on_tamper_and_budget_violations() {
        let cfg = FastCdcConfig::SMALL_4K;
        let basis = deterministic_bytes(128 * 1024, 0x1111_2222_3333_4444);
        let mut target = basis.clone();
        target[64 * 1024] ^= 0x40;

        let basis_recipe = chunk_bytes_fastcdc(&basis, cfg).expect("basis recipe");
        let target_recipe = chunk_bytes_fastcdc(&target, cfg).expect("target recipe");
        let basis_digests: BTreeSet<[u8; 32]> = basis_recipe.chunks.iter().map(|c| c.blake3_digest).collect();
        let plan = plan_missing_chunks(&target_recipe, &basis_digests);
        assert!(!plan.missing_chunks.is_empty());

        let mut basis_map = BTreeMap::new();
        for chunk in &basis_recipe.chunks {
            let _prev = basis_map.insert(chunk.blake3_digest, chunk.slice(&basis).expect("basis slice"));
        }
        let mut wire_owned = Vec::new();
        for missing in &plan.missing_chunks {
            let chunk = target_recipe.chunks[missing.recipe_index];
            wire_owned.push((chunk.blake3_digest, chunk.slice(&target).expect("target slice").to_vec()));
        }
        let wire_map: BTreeMap<[u8; 32], &[u8]> = wire_owned.iter().map(|(d, b)| (*d, b.as_slice())).collect();

        // 1. Wire budget exceeded fails closed.
        let budget_err = verify_and_reconstruct_fastcdc_delta(
            &target_recipe,
            &basis_map,
            &wire_map,
            plan.wire_transfer_bytes.saturating_sub(1),
        )
        .expect_err("wire budget underflow must fail closed");
        assert!(matches!(budget_err, FastCdcVerifyError::WireBudgetExceeded { .. }));

        // 2. 1-bit wire chunk tamper fails closed.
        let mut bad_wire_owned = wire_owned.clone();
        bad_wire_owned[0].1[0] ^= 0x01;
        let bad_wire_map: BTreeMap<[u8; 32], &[u8]> = bad_wire_owned.iter().map(|(d, b)| (*d, b.as_slice())).collect();
        let wire_err =
            verify_and_reconstruct_fastcdc_delta(&target_recipe, &basis_map, &bad_wire_map, plan.wire_transfer_bytes)
                .expect_err("tampered wire chunk must fail closed");
        assert!(matches!(wire_err, FastCdcVerifyError::ChunkDigestMismatch {
            source: FastCdcChunkSource::Wire,
            ..
        }));

        // 3. 1-bit basis chunk tamper fails closed.
        let mut tampered_basis_chunk = basis_recipe.chunks[0].slice(&basis).expect("basis slice").to_vec();
        tampered_basis_chunk[0] ^= 0x80;
        let mut bad_basis_map = basis_map.clone();
        let _prev = bad_basis_map.insert(basis_recipe.chunks[0].blake3_digest, tampered_basis_chunk.as_slice());
        let basis_err =
            verify_and_reconstruct_fastcdc_delta(&target_recipe, &bad_basis_map, &wire_map, plan.wire_transfer_bytes)
                .expect_err("tampered basis chunk must fail closed");
        assert!(matches!(basis_err, FastCdcVerifyError::ChunkDigestMismatch {
            source: FastCdcChunkSource::Basis,
            ..
        }));

        // 4. 1-bit final target BLAKE3 tamper fails closed.
        let mut bad_target_recipe = target_recipe.clone();
        bad_target_recipe.payload_blake3[0] ^= 0x01;
        let digest_err =
            verify_and_reconstruct_fastcdc_delta(&bad_target_recipe, &basis_map, &wire_map, plan.wire_transfer_bytes)
                .expect_err("tampered final digest must fail closed");
        assert!(matches!(digest_err, FastCdcVerifyError::TargetDigestMismatch { .. }));

        // 5. Forged LocalDedup before wire verification fails closed.
        let mut verifier =
            FastCdcDeltaVerifier::start(target_recipe.clone(), plan.wire_transfer_bytes).expect("start verifier");
        let first_slice = target_recipe.chunks[0].slice(&target).expect("first slice");
        let dedup_err = verifier
            .verify_next_chunk(FastCdcChunkSource::LocalDedup, first_slice)
            .expect_err("unverified LocalDedup must fail closed");
        assert!(matches!(dedup_err, FastCdcVerifyError::UnverifiedLocalDedup { index: 0, .. }));

        // 6. Early finish fails closed.
        let early_verifier =
            FastCdcDeltaVerifier::start(target_recipe.clone(), plan.wire_transfer_bytes).expect("start verifier");
        assert!(matches!(
            early_verifier.finish(),
            Err(FastCdcVerifyError::IncompleteReconstruction { verified_chunks: 0, .. })
        ));

        // 7. Malformed recipe total_bytes fails closed on start.
        let mut bad_len_recipe = target_recipe;
        bad_len_recipe.total_bytes = bad_len_recipe.total_bytes.saturating_add(1);
        assert!(matches!(
            FastCdcDeltaVerifier::start(bad_len_recipe, plan.wire_transfer_bytes),
            Err(FastCdcVerifyError::RecipeTotalBytesMismatch { .. })
        ));
    }
}
