//! Deterministic, `#![no_std]` FastCDC (Gear-hash content-defined chunking) and
//! pure chunk-level delta planning.
//!
//! Uses a deterministic 256-entry 64-bit Gear hash table with normalized
//! two-mask cut-point detection (`mask_s` below `avg_size`, `mask_l` from
//! `avg_size` to `max_size`).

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
}
