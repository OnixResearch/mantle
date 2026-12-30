//! Deterministic, `#![no_std]`, instruction-shift-resilient binary/ELF delta
//! codec with fail-closed BLAKE3 verification.
//!
//! Unlike chunk-only FastCDC (which loses reuse when small code insertions
//! shift subsequent `.text` offsets and mutate relative branch/call
//! displacements across 16 KiB–64 KiB chunk boundaries), this codec indexes
//! fine-grained anchors in the basis payload and tracks the active offset delta
//! with compact `CopyCursor`, `CopyRel`, `CopyAbs`, `Replace`, and `Literal`
//! opcodes.
//!
//! # Wire Format (Version 1)
//! - Header (88 bytes):
//!   - `magic`: `[u8; 4]` = `b"CDEL"`
//!   - `version`: `u8` = `1`
//!   - `flags`: `u8` = `0`
//!   - `reserved`: `[u8; 2]` = `[0, 0]`
//!   - `basis_len`: `u64` (little-endian)
//!   - `target_len`: `u64` (little-endian)
//!   - `basis_blake3`: `[u8; 32]`
//!   - `target_blake3`: `[u8; 32]`
//! - Opcode stream (variable bytes, canonical LEB128 varints)
//! - Trailer (32 bytes):
//!   - `patch_blake3`: `[u8; 32]` = `BLAKE3(header || opcode_stream)`

use alloc::vec;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use crate::fastcdc::BASIS_POINTS_SCALE;

/// Magic bytes identifying a Crunch binary delta wire payload.
pub const BINARY_DELTA_MAGIC: [u8; 4] = *b"CDEL";

/// Wire format version 1.
pub const BINARY_DELTA_VERSION_V1: u8 = 1;

/// Fixed byte length of the binary delta wire header.
pub const BINARY_DELTA_HEADER_BYTES: usize = 88;

/// Fixed byte length of the binary delta integrity trailer (BLAKE3 digest).
pub const BINARY_DELTA_TRAILER_BYTES: usize = 32;

/// Minimum valid wire length (`header + trailer`).
pub const BINARY_DELTA_MIN_WIRE_BYTES: usize = BINARY_DELTA_HEADER_BYTES + BINARY_DELTA_TRAILER_BYTES;

/// Maximum payload length accepted by the binary delta codec (256 MiB).
pub const MAX_BINARY_DELTA_PAYLOAD_BYTES: usize = 268_435_456;

/// Minimum anchor length in bytes.
pub const MIN_ANCHOR_LEN: usize = 8;

/// Maximum anchor length in bytes.
pub const MAX_ANCHOR_LEN: usize = 32;

/// Minimum index stride in bytes.
pub const MIN_INDEX_STRIDE: usize = 1;

/// Maximum index stride in bytes.
pub const MAX_INDEX_STRIDE: usize = 64;

/// Minimum hash-table bit width (`2^8 = 256` buckets).
pub const MIN_HASH_TABLE_BITS: u32 = 8;

/// Maximum hash-table bit width (`2^21 = 2,097,152` buckets).
pub const MAX_HASH_TABLE_BITS: u32 = 21;

/// Minimum match length for hash-table matches.
pub const MIN_MATCH_LEN_BOUND: usize = 6;

/// Maximum match length threshold.
pub const MAX_MATCH_LEN_BOUND: usize = 256;

/// Minimum match length for predicted-cursor matches (where `CopyCursor` costs
/// only 2 bytes).
const MIN_PREDICTED_MATCH_LEN: usize = 6;

/// Minimum match length when `match_b == basis_cursor` (exact cursor hit).
const MIN_EXACT_CURSOR_MATCH_LEN: usize = 4;

/// Sentinel value for an unoccupied hash bucket slot.
const EMPTY_SLOT: u32 = u32::MAX;

/// Opcode: copy `len` bytes from absolute `offset` in basis; sets
/// `basis_cursor = offset + len`.
const OP_COPY_ABS: u8 = 0x01;

/// Opcode: copy `len` bytes from `basis_cursor + delta` in basis; sets
/// `basis_cursor = offset + len`.
const OP_COPY_REL: u8 = 0x02;

/// Opcode: emit `len` literal bytes without advancing `basis_cursor`
/// (insertion).
const OP_LITERAL: u8 = 0x03;

/// Opcode: emit `len` literal bytes and advance `basis_cursor += len`
/// (in-place replacement, e.g. shifted `rel32` call/branch target).
const OP_REPLACE: u8 = 0x04;

/// Opcode: copy `len` bytes from `basis_cursor` in basis; sets
/// `basis_cursor += len`.
const OP_COPY_CURSOR: u8 = 0x05;

const _: () = assert!(BINARY_DELTA_HEADER_BYTES == 88);
const _: () = assert!(BINARY_DELTA_TRAILER_BYTES == 32);
const _: () = assert!(BINARY_DELTA_MIN_WIRE_BYTES == 120);
const _: () = assert!(MAX_BINARY_DELTA_PAYLOAD_BYTES < u32::MAX as usize);

/// Deterministic configuration for [`encode_binary_delta`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BinaryDeltaConfig {
    /// Byte length of each indexed basis anchor (`8..=32`).
    pub anchor_len: usize,
    /// Byte step between indexed positions in the basis (`1..=64`).
    pub index_stride: usize,
    /// Minimum match length for non-predicted hash matches (`6..=256`).
    pub min_match_len: usize,
    /// Upper bound on `log2` of the 2-way bucket count (`8..=21`).
    pub max_table_bits: u32,
}

impl BinaryDeltaConfig {
    /// Balanced default tuned for static ELF / musl binaries (`anchor=12`,
    /// `stride=8`, `min_match=12`, `max_table_bits=19`).
    pub const DEFAULT_ELF: Self = Self {
        anchor_len: 12,
        index_stride: 8,
        min_match_len: 12,
        max_table_bits: 19,
    };

    /// High-density preset with finer anchor indexing (`anchor=8`, `stride=4`,
    /// `min_match=8`, `max_table_bits=20`).
    pub const HIGH_RATIO_ELF: Self = Self {
        anchor_len: 8,
        index_stride: 4,
        min_match_len: 8,
        max_table_bits: 20,
    };

    /// Validates all configuration bounds fail-closed.
    pub fn validate(&self) -> Result<(), BinaryDeltaError> {
        if !(MIN_ANCHOR_LEN..=MAX_ANCHOR_LEN).contains(&self.anchor_len) {
            return Err(BinaryDeltaError::InvalidConfig {
                reason: "anchor_len out of allowed bounds (8..=32)",
            });
        }
        if !(MIN_INDEX_STRIDE..=MAX_INDEX_STRIDE).contains(&self.index_stride) {
            return Err(BinaryDeltaError::InvalidConfig {
                reason: "index_stride out of allowed bounds (1..=64)",
            });
        }
        if !(MIN_MATCH_LEN_BOUND..=MAX_MATCH_LEN_BOUND).contains(&self.min_match_len) {
            return Err(BinaryDeltaError::InvalidConfig {
                reason: "min_match_len out of allowed bounds (6..=256)",
            });
        }
        if self.min_match_len < self.anchor_len {
            return Err(BinaryDeltaError::InvalidConfig {
                reason: "min_match_len must be >= anchor_len",
            });
        }
        if !(MIN_HASH_TABLE_BITS..=MAX_HASH_TABLE_BITS).contains(&self.max_table_bits) {
            return Err(BinaryDeltaError::InvalidConfig {
                reason: "max_table_bits out of allowed bounds (8..=21)",
            });
        }
        Ok(())
    }
}

impl Default for BinaryDeltaConfig {
    fn default() -> Self {
        Self::DEFAULT_ELF
    }
}

/// Fail-closed error type for binary delta encoding, inspection, and decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryDeltaError {
    InvalidConfig {
        reason: &'static str,
    },
    PayloadTooLarge {
        len: usize,
        max_bytes: usize,
    },
    WireTooShort {
        actual: usize,
        min_bytes: usize,
    },
    PatchIntegrityMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    InvalidMagic {
        actual: [u8; 4],
    },
    UnsupportedVersion {
        version: u8,
    },
    NonZeroReservedHeader {
        flags: u8,
        reserved: [u8; 2],
    },
    TargetBudgetExceeded {
        declared_target_bytes: u64,
        max_target_bytes: u64,
    },
    BasisLengthMismatch {
        expected: u64,
        actual: u64,
    },
    BasisDigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    TruncatedStream,
    VarintOverflow,
    NonCanonicalVarint,
    InvalidOpcode {
        opcode: u8,
    },
    ZeroLengthOp {
        opcode: u8,
    },
    CopyOutOfBounds {
        basis_len: usize,
        offset: i128,
        len: u64,
    },
    TargetLengthOverflow {
        declared: u64,
        attempted: u64,
    },
    TargetLengthMismatch {
        expected: u64,
        actual: u64,
    },
    TargetDigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
}

impl fmt::Display for BinaryDeltaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid binary delta config: {reason}"),
            Self::PayloadTooLarge { len, max_bytes } => {
                write!(f, "payload length {len} exceeds maximum {max_bytes} bytes")
            }
            Self::WireTooShort { actual, min_bytes } => {
                write!(f, "binary delta wire payload too short: {actual} < {min_bytes} bytes")
            }
            Self::PatchIntegrityMismatch { .. } => {
                write!(f, "binary delta wire payload failed BLAKE3 integrity trailer check")
            }
            Self::InvalidMagic { actual } => write!(f, "invalid binary delta magic bytes: {actual:?}"),
            Self::UnsupportedVersion { version } => {
                write!(f, "unsupported binary delta wire version: {version}")
            }
            Self::NonZeroReservedHeader { flags, reserved } => {
                write!(f, "non-zero reserved header fields: flags={flags:#x} reserved={reserved:?}")
            }
            Self::TargetBudgetExceeded {
                declared_target_bytes,
                max_target_bytes,
            } => {
                write!(f, "declared target length {declared_target_bytes} exceeds max budget {max_target_bytes} bytes")
            }
            Self::BasisLengthMismatch { expected, actual } => {
                write!(f, "basis length mismatch: expected {expected} bytes, got {actual}")
            }
            Self::BasisDigestMismatch { .. } => {
                write!(f, "basis payload failed BLAKE3 digest verification")
            }
            Self::TruncatedStream => write!(f, "binary delta opcode stream truncated"),
            Self::VarintOverflow => write!(f, "binary delta varint overflowed u64"),
            Self::NonCanonicalVarint => write!(f, "binary delta contains non-canonical varint encoding"),
            Self::InvalidOpcode { opcode } => write!(f, "unknown binary delta opcode: {opcode:#04x}"),
            Self::ZeroLengthOp { opcode } => write!(f, "binary delta opcode {opcode:#04x} has zero length"),
            Self::CopyOutOfBounds { basis_len, offset, len } => {
                write!(f, "binary delta copy out of bounds: offset={offset}, len={len}, basis_len={basis_len}")
            }
            Self::TargetLengthOverflow { declared, attempted } => {
                write!(f, "binary delta output overflowed declared target length: {attempted} > {declared}")
            }
            Self::TargetLengthMismatch { expected, actual } => {
                write!(f, "reconstructed target length mismatch: expected {expected}, got {actual}")
            }
            Self::TargetDigestMismatch { .. } => {
                write!(f, "reconstructed target failed whole-payload BLAKE3 verification")
            }
        }
    }
}

impl Error for BinaryDeltaError {}

/// Parsed, integrity-verified header of a binary delta wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryDeltaHeader {
    pub version: u8,
    pub basis_len: u64,
    pub target_len: u64,
    pub basis_blake3: [u8; 32],
    pub target_blake3: [u8; 32],
    pub wire_bytes: u64,
}

/// Deterministic accounting statistics for an encoded or decoded binary delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryDeltaStats {
    pub basis_bytes: u64,
    pub target_bytes: u64,
    pub wire_bytes: u64,
    pub copied_bytes: u64,
    pub literal_bytes: u64,
    pub copy_ops: u64,
    pub literal_ops: u64,
    pub replace_ops: u64,
    /// Conservative wire reduction in basis points (`0..=10_000`). Zero when
    /// `wire_bytes >= target_bytes`.
    pub bandwidth_savings_bps: u16,
}

impl BinaryDeltaStats {
    /// Conservative wire ratio in basis points (`0..=10_000`).
    pub const fn wire_ratio_bps(&self) -> u16 {
        if self.target_bytes == 0 {
            return 0;
        }
        10_000u16.saturating_sub(self.bandwidth_savings_bps)
    }
}

/// Output of [`encode_binary_delta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedBinaryDelta {
    pub wire_bytes: Vec<u8>,
    pub basis_blake3: [u8; 32],
    pub target_blake3: [u8; 32],
    pub stats: BinaryDeltaStats,
}

/// Linear, non-forgeable cryptographic witness attesting that a binary delta
/// wire stream passed patch integrity verification, basis BLAKE3 verification,
/// canonical opcode decoding, exact target length verification, and final
/// whole-payload BLAKE3 verification.
///
/// # Security Invariants
/// - Strictly private fields: cannot be constructed via struct literal outside
///   `crunch_delta_core::binary_delta`.
/// - No `pub fn new`, no `Default`, no `Deserialize`.
/// - Linear resource (no `Clone`, no `Copy`): cannot be duplicated once minted.
///
/// ```compile_fail
/// use crunch_delta_core::binary_delta::VerifiedBinaryDelta;
///
/// let _forged = VerifiedBinaryDelta {
///     basis_blake3: [0u8; 32],
///     target_blake3: [0u8; 32],
///     stats: unimplemented!(),
/// };
/// ```
///
/// ```compile_fail
/// use crunch_delta_core::binary_delta::VerifiedBinaryDelta;
///
/// let _forged: VerifiedBinaryDelta = Default::default();
/// ```
///
/// ```compile_fail
/// use crunch_delta_core::binary_delta::VerifiedBinaryDelta;
///
/// fn forge_clone(w: &VerifiedBinaryDelta) -> VerifiedBinaryDelta {
///     w.clone()
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedBinaryDelta {
    basis_blake3: [u8; 32],
    target_blake3: [u8; 32],
    stats: BinaryDeltaStats,
}

impl VerifiedBinaryDelta {
    /// Verified BLAKE3 digest of the basis payload.
    pub const fn basis_blake3(&self) -> [u8; 32] {
        self.basis_blake3
    }

    /// Verified BLAKE3 digest of the reconstructed target payload.
    pub const fn target_blake3(&self) -> [u8; 32] {
        self.target_blake3
    }

    /// Verified accounting statistics for the reconstructed delta.
    pub const fn stats(&self) -> BinaryDeltaStats {
        self.stats
    }

    /// Verified bandwidth savings in basis points (`0..=10_000`).
    pub const fn bandwidth_savings_bps(&self) -> u16 {
        self.stats.bandwidth_savings_bps
    }
}

/// Inspects and integrity-verifies the binary delta wire header without
/// requiring the basis payload.
pub fn inspect_binary_delta_header(wire_delta: &[u8]) -> Result<BinaryDeltaHeader, BinaryDeltaError> {
    if wire_delta.len() < BINARY_DELTA_MIN_WIRE_BYTES {
        return Err(BinaryDeltaError::WireTooShort {
            actual: wire_delta.len(),
            min_bytes: BINARY_DELTA_MIN_WIRE_BYTES,
        });
    }

    let body_end = wire_delta.len().saturating_sub(BINARY_DELTA_TRAILER_BYTES);
    let body = &wire_delta[..body_end];
    let expected_patch_digest = read_digest_32(&wire_delta[body_end..]);
    let actual_patch_digest = *blake3::hash(body).as_bytes();
    if actual_patch_digest != expected_patch_digest {
        return Err(BinaryDeltaError::PatchIntegrityMismatch {
            expected: expected_patch_digest,
            actual: actual_patch_digest,
        });
    }

    let magic = [wire_delta[0], wire_delta[1], wire_delta[2], wire_delta[3]];
    if magic != BINARY_DELTA_MAGIC {
        return Err(BinaryDeltaError::InvalidMagic { actual: magic });
    }

    let version = wire_delta[4];
    if version != BINARY_DELTA_VERSION_V1 {
        return Err(BinaryDeltaError::UnsupportedVersion { version });
    }

    let flags = wire_delta[5];
    let reserved = [wire_delta[6], wire_delta[7]];
    if flags != 0 || reserved != [0, 0] {
        return Err(BinaryDeltaError::NonZeroReservedHeader { flags, reserved });
    }

    let basis_len = read_u64_le(&wire_delta[8..16]);
    let target_len = read_u64_le(&wire_delta[16..24]);
    let basis_blake3 = read_digest_32(&wire_delta[24..56]);
    let target_blake3 = read_digest_32(&wire_delta[56..88]);

    Ok(BinaryDeltaHeader {
        version,
        basis_len,
        target_len,
        basis_blake3,
        target_blake3,
        wire_bytes: u64::try_from(wire_delta.len()).unwrap_or(u64::MAX),
    })
}

/// Deterministically encodes a fail-closed binary delta transforming `basis`
/// into `target`.
pub fn encode_binary_delta(
    basis: &[u8],
    target: &[u8],
    config: BinaryDeltaConfig,
) -> Result<EncodedBinaryDelta, BinaryDeltaError> {
    config.validate()?;
    if basis.len() > MAX_BINARY_DELTA_PAYLOAD_BYTES {
        return Err(BinaryDeltaError::PayloadTooLarge {
            len: basis.len(),
            max_bytes: MAX_BINARY_DELTA_PAYLOAD_BYTES,
        });
    }
    if target.len() > MAX_BINARY_DELTA_PAYLOAD_BYTES {
        return Err(BinaryDeltaError::PayloadTooLarge {
            len: target.len(),
            max_bytes: MAX_BINARY_DELTA_PAYLOAD_BYTES,
        });
    }

    let basis_blake3 = *blake3::hash(basis).as_bytes();
    let target_blake3 = *blake3::hash(target).as_bytes();

    let mut wire = Vec::with_capacity(BINARY_DELTA_MIN_WIRE_BYTES.saturating_add(target.len() / 8));
    write_header(&mut wire, basis.len() as u64, target.len() as u64, &basis_blake3, &target_blake3);

    let mut copied_bytes = 0u64;
    let mut literal_bytes = 0u64;
    let mut copy_ops = 0u64;
    let mut literal_ops = 0u64;
    let mut replace_ops = 0u64;

    if !target.is_empty() {
        if basis.len() < config.anchor_len || target.len() < MIN_EXACT_CURSOR_MATCH_LEN {
            emit_literal(&mut wire, target);
            literal_bytes = literal_bytes.saturating_add(target.len() as u64);
            literal_ops = literal_ops.saturating_add(1);
        } else {
            let index = AnchorIndex::build(basis, config);
            let mut t_pos = 0usize;
            let mut lit_start = 0usize;
            let mut basis_cursor = 0usize;
            let mut last_delta = 0isize;

            while t_pos < target.len() {
                let maybe_match =
                    find_best_match(basis, target, t_pos, lit_start, basis_cursor, last_delta, &index, config);

                if let Some((match_b, match_t, match_len)) = maybe_match {
                    debug_assert!(match_t >= lit_start);
                    debug_assert!(match_len > 0);
                    if match_t > lit_start {
                        let lit_slice = &target[lit_start..match_t];
                        let lit_len = lit_slice.len();
                        if basis_cursor.checked_add(lit_len) == Some(match_b) {
                            emit_replace(&mut wire, lit_slice);
                            basis_cursor = match_b;
                            replace_ops = replace_ops.saturating_add(1);
                        } else {
                            emit_literal(&mut wire, lit_slice);
                            literal_ops = literal_ops.saturating_add(1);
                        }
                        literal_bytes = literal_bytes.saturating_add(lit_len as u64);
                    }

                    emit_copy(&mut wire, basis_cursor, match_b, match_len);
                    basis_cursor = match_b.saturating_add(match_len);
                    last_delta = (match_b as isize).wrapping_sub(match_t as isize);
                    copied_bytes = copied_bytes.saturating_add(match_len as u64);
                    copy_ops = copy_ops.saturating_add(1);

                    t_pos = match_t.saturating_add(match_len);
                    lit_start = t_pos;
                } else {
                    t_pos = t_pos.saturating_add(1);
                }
            }

            if lit_start < target.len() {
                let tail = &target[lit_start..];
                emit_literal(&mut wire, tail);
                literal_bytes = literal_bytes.saturating_add(tail.len() as u64);
                literal_ops = literal_ops.saturating_add(1);
            }
        }
    }

    let patch_digest = *blake3::hash(&wire).as_bytes();
    wire.extend_from_slice(&patch_digest);

    let wire_bytes_len = wire.len() as u64;
    let target_bytes_len = target.len() as u64;
    let stats = BinaryDeltaStats {
        basis_bytes: basis.len() as u64,
        target_bytes: target_bytes_len,
        wire_bytes: wire_bytes_len,
        copied_bytes,
        literal_bytes,
        copy_ops,
        literal_ops,
        replace_ops,
        bandwidth_savings_bps: compute_savings_bps(target_bytes_len, wire_bytes_len),
    };

    Ok(EncodedBinaryDelta {
        wire_bytes: wire,
        basis_blake3,
        target_blake3,
        stats,
    })
}

/// Fail-closed decoder and verifier that reconstructs the exact target payload
/// from `basis` and `wire_delta`, enforcing patch integrity, basis digest,
/// target budget, canonical opcode framing, exact length, and whole-payload
/// BLAKE3 digest before minting a linear [`VerifiedBinaryDelta`] witness.
pub fn decode_and_verify_binary_delta(
    basis: &[u8],
    wire_delta: &[u8],
    max_target_bytes: u64,
) -> Result<(Vec<u8>, VerifiedBinaryDelta), BinaryDeltaError> {
    let header = inspect_binary_delta_header(wire_delta)?;

    if header.target_len > max_target_bytes {
        return Err(BinaryDeltaError::TargetBudgetExceeded {
            declared_target_bytes: header.target_len,
            max_target_bytes,
        });
    }

    let basis_len_u64 = u64::try_from(basis.len()).unwrap_or(u64::MAX);
    if basis_len_u64 != header.basis_len {
        return Err(BinaryDeltaError::BasisLengthMismatch {
            expected: header.basis_len,
            actual: basis_len_u64,
        });
    }

    let actual_basis_digest = *blake3::hash(basis).as_bytes();
    if actual_basis_digest != header.basis_blake3 {
        return Err(BinaryDeltaError::BasisDigestMismatch {
            expected: header.basis_blake3,
            actual: actual_basis_digest,
        });
    }

    let target_len_usize = usize::try_from(header.target_len).map_err(|_| BinaryDeltaError::TargetBudgetExceeded {
        declared_target_bytes: header.target_len,
        max_target_bytes,
    })?;
    if target_len_usize > MAX_BINARY_DELTA_PAYLOAD_BYTES {
        return Err(BinaryDeltaError::PayloadTooLarge {
            len: target_len_usize,
            max_bytes: MAX_BINARY_DELTA_PAYLOAD_BYTES,
        });
    }

    let op_stream_end = wire_delta.len().saturating_sub(BINARY_DELTA_TRAILER_BYTES);
    let op_stream = &wire_delta[BINARY_DELTA_HEADER_BYTES..op_stream_end];

    let mut output = Vec::with_capacity(target_len_usize);
    let mut cursor = 0usize;
    let mut basis_cursor = 0usize;
    let mut copied_bytes = 0u64;
    let mut literal_bytes = 0u64;
    let mut copy_ops = 0u64;
    let mut literal_ops = 0u64;
    let mut replace_ops = 0u64;

    while cursor < op_stream.len() {
        let opcode = op_stream[cursor];
        cursor = cursor.saturating_add(1);

        match opcode {
            OP_COPY_ABS => {
                let offset = decode_uvarint(op_stream, &mut cursor)?;
                let len = decode_uvarint(op_stream, &mut cursor)?;
                apply_copy(basis, &mut output, &mut basis_cursor, i128::from(offset), len, opcode, header.target_len)?;
                copied_bytes = copied_bytes.saturating_add(len);
                copy_ops = copy_ops.saturating_add(1);
            }
            OP_COPY_REL => {
                let delta = decode_svarint(op_stream, &mut cursor)?;
                let len = decode_uvarint(op_stream, &mut cursor)?;
                let offset = i128::from(basis_cursor as u64).saturating_add(i128::from(delta));
                apply_copy(basis, &mut output, &mut basis_cursor, offset, len, opcode, header.target_len)?;
                copied_bytes = copied_bytes.saturating_add(len);
                copy_ops = copy_ops.saturating_add(1);
            }
            OP_COPY_CURSOR => {
                let len = decode_uvarint(op_stream, &mut cursor)?;
                let offset = i128::from(basis_cursor as u64);
                apply_copy(basis, &mut output, &mut basis_cursor, offset, len, opcode, header.target_len)?;
                copied_bytes = copied_bytes.saturating_add(len);
                copy_ops = copy_ops.saturating_add(1);
            }
            OP_LITERAL => {
                let len = decode_uvarint(op_stream, &mut cursor)?;
                apply_literal(op_stream, &mut cursor, &mut output, len, opcode, header.target_len)?;
                literal_bytes = literal_bytes.saturating_add(len);
                literal_ops = literal_ops.saturating_add(1);
            }
            OP_REPLACE => {
                let len = decode_uvarint(op_stream, &mut cursor)?;
                apply_literal(op_stream, &mut cursor, &mut output, len, opcode, header.target_len)?;
                let len_usize = usize::try_from(len).map_err(|_| BinaryDeltaError::TargetLengthOverflow {
                    declared: header.target_len,
                    attempted: u64::MAX,
                })?;
                basis_cursor = basis_cursor.saturating_add(len_usize);
                literal_bytes = literal_bytes.saturating_add(len);
                replace_ops = replace_ops.saturating_add(1);
            }
            _ => return Err(BinaryDeltaError::InvalidOpcode { opcode }),
        }
    }

    let actual_target_len = u64::try_from(output.len()).unwrap_or(u64::MAX);
    if actual_target_len != header.target_len {
        return Err(BinaryDeltaError::TargetLengthMismatch {
            expected: header.target_len,
            actual: actual_target_len,
        });
    }

    let actual_target_digest = *blake3::hash(&output).as_bytes();
    if actual_target_digest != header.target_blake3 {
        return Err(BinaryDeltaError::TargetDigestMismatch {
            expected: header.target_blake3,
            actual: actual_target_digest,
        });
    }

    let stats = BinaryDeltaStats {
        basis_bytes: header.basis_len,
        target_bytes: header.target_len,
        wire_bytes: header.wire_bytes,
        copied_bytes,
        literal_bytes,
        copy_ops,
        literal_ops,
        replace_ops,
        bandwidth_savings_bps: compute_savings_bps(header.target_len, header.wire_bytes),
    };

    let witness = VerifiedBinaryDelta {
        basis_blake3: header.basis_blake3,
        target_blake3: header.target_blake3,
        stats,
    };

    Ok((output, witness))
}

fn apply_copy(
    basis: &[u8],
    output: &mut Vec<u8>,
    basis_cursor: &mut usize,
    offset: i128,
    len: u64,
    opcode: u8,
    declared_target_len: u64,
) -> Result<(), BinaryDeltaError> {
    if len == 0 {
        return Err(BinaryDeltaError::ZeroLengthOp { opcode });
    }
    let attempted_len = (output.len() as u64).saturating_add(len);
    if attempted_len > declared_target_len {
        return Err(BinaryDeltaError::TargetLengthOverflow {
            declared: declared_target_len,
            attempted: attempted_len,
        });
    }
    let start = usize::try_from(offset).map_err(|_| BinaryDeltaError::CopyOutOfBounds {
        basis_len: basis.len(),
        offset,
        len,
    })?;
    let len_usize = usize::try_from(len).map_err(|_| BinaryDeltaError::CopyOutOfBounds {
        basis_len: basis.len(),
        offset,
        len,
    })?;
    let end = start.checked_add(len_usize).ok_or(BinaryDeltaError::CopyOutOfBounds {
        basis_len: basis.len(),
        offset,
        len,
    })?;
    let slice = basis.get(start..end).ok_or(BinaryDeltaError::CopyOutOfBounds {
        basis_len: basis.len(),
        offset,
        len,
    })?;
    output.extend_from_slice(slice);
    *basis_cursor = end;
    Ok(())
}

fn apply_literal(
    op_stream: &[u8],
    cursor: &mut usize,
    output: &mut Vec<u8>,
    len: u64,
    opcode: u8,
    declared_target_len: u64,
) -> Result<(), BinaryDeltaError> {
    if len == 0 {
        return Err(BinaryDeltaError::ZeroLengthOp { opcode });
    }
    let attempted_len = (output.len() as u64).saturating_add(len);
    if attempted_len > declared_target_len {
        return Err(BinaryDeltaError::TargetLengthOverflow {
            declared: declared_target_len,
            attempted: attempted_len,
        });
    }
    let len_usize = usize::try_from(len).map_err(|_| BinaryDeltaError::TruncatedStream)?;
    let end = cursor.checked_add(len_usize).ok_or(BinaryDeltaError::TruncatedStream)?;
    let slice = op_stream.get(*cursor..end).ok_or(BinaryDeltaError::TruncatedStream)?;
    output.extend_from_slice(slice);
    *cursor = end;
    Ok(())
}

/// 2-way associative deterministic anchor index over `basis`.
struct AnchorIndex {
    buckets: Vec<[u32; 2]>,
    mask: usize,
    anchor_len: usize,
}

impl AnchorIndex {
    fn build(basis: &[u8], config: BinaryDeltaConfig) -> Self {
        let anchor_len = config.anchor_len;
        let stride = config.index_stride;
        let max_buckets = 1usize << config.max_table_bits;
        let approx_entries = basis.len().saturating_sub(anchor_len) / stride + 1;
        let bucket_count = approx_entries.next_power_of_two().clamp(1usize << MIN_HASH_TABLE_BITS, max_buckets);
        let mask = bucket_count.saturating_sub(1);
        let mut buckets = vec![[EMPTY_SLOT; 2]; bucket_count];

        let last_start = basis.len().saturating_sub(anchor_len);
        let mut pos = 0usize;
        while pos <= last_start {
            let h = hash_anchor(&basis[pos..pos + anchor_len]);
            let idx = (h as usize) & mask;
            let slot = &mut buckets[idx];
            let pos_u32 = pos as u32;
            if slot[0] == EMPTY_SLOT {
                slot[0] = pos_u32;
            } else {
                slot[1] = pos_u32;
            }
            pos = pos.saturating_add(stride);
        }

        Self {
            buckets,
            mask,
            anchor_len,
        }
    }

    fn candidates(&self, anchor: &[u8]) -> [u32; 2] {
        debug_assert_eq!(anchor.len(), self.anchor_len);
        let h = hash_anchor(anchor);
        self.buckets[(h as usize) & self.mask]
    }
}

#[inline]
fn hash_anchor(anchor: &[u8]) -> u64 {
    debug_assert!(anchor.len() >= MIN_ANCHOR_LEN);
    let head = u64::from_le_bytes([
        anchor[0], anchor[1], anchor[2], anchor[3], anchor[4], anchor[5], anchor[6], anchor[7],
    ]);
    let tail_start = anchor.len().saturating_sub(8);
    let tail = u64::from_le_bytes([
        anchor[tail_start],
        anchor[tail_start + 1],
        anchor[tail_start + 2],
        anchor[tail_start + 3],
        anchor[tail_start + 4],
        anchor[tail_start + 5],
        anchor[tail_start + 6],
        anchor[tail_start + 7],
    ]);
    let mut mixed = head ^ tail.rotate_left(29).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    mixed ^ (mixed >> 31)
}

fn find_best_match(
    basis: &[u8],
    target: &[u8],
    t_pos: usize,
    lit_start: usize,
    basis_cursor: usize,
    last_delta: isize,
    index: &AnchorIndex,
    config: BinaryDeltaConfig,
) -> Option<(usize, usize, usize)> {
    // Fast path: check the predicted basis offset implied by the active shift
    // delta (`last_delta`). This immediately re-syncs after scattered 1–4 byte
    // rel32/pointer mutations in `.text` / `.rodata` without touching the hash
    // table.
    if let Some(pred_b) = t_pos.checked_add_signed(last_delta)
        && pred_b < basis.len()
        && basis[pred_b] == target[t_pos]
    {
        let matched = common_prefix_len(&basis[pred_b..], &target[t_pos..]);
        let pending_lit = t_pos.saturating_sub(lit_start);
        let min_needed = if basis_cursor.checked_add(pending_lit) == Some(pred_b) {
            MIN_EXACT_CURSOR_MATCH_LEN
        } else {
            MIN_PREDICTED_MATCH_LEN
        };
        if matched >= min_needed {
            return Some((pred_b, t_pos, matched));
        }
    }

    // Slow path: anchor hash lookup for arbitrary insertions, deletions, and
    // reordered functions/sections.
    let anchor_end = t_pos.checked_add(config.anchor_len)?;
    if anchor_end > target.len() {
        return None;
    }

    let candidates = index.candidates(&target[t_pos..anchor_end]);
    let mut best: Option<(usize, usize, usize)> = None;

    for cand in candidates {
        if cand == EMPTY_SLOT {
            continue;
        }
        let cand_b = cand as usize;
        if basis.get(cand_b..cand_b.saturating_add(config.anchor_len)) != Some(&target[t_pos..anchor_end]) {
            continue;
        }

        // Extend backward up to `lit_start` to recover exact match start even
        // when `index_stride > 1`.
        let max_back = cand_b.min(t_pos.saturating_sub(lit_start));
        let mut back = 0usize;
        while back < max_back && basis[cand_b - back - 1] == target[t_pos - back - 1] {
            back = back.saturating_add(1);
        }

        let start_b = cand_b.saturating_sub(back);
        let start_t = t_pos.saturating_sub(back);
        let forward = common_prefix_len(&basis[cand_b + config.anchor_len..], &target[anchor_end..]);
        let total_len = back.saturating_add(config.anchor_len).saturating_add(forward);

        if total_len >= config.min_match_len {
            let replace_best = match best {
                None => true,
                Some((best_b, _, best_len)) => total_len > best_len || (total_len == best_len && start_b < best_b),
            };
            if replace_best {
                best = Some((start_b, start_t, total_len));
            }
        }
    }

    best
}

fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let max_len = a.len().min(b.len());
    let a = &a[..max_len];
    let b = &b[..max_len];
    let mut matched = 0usize;
    let mut a_chunks = a.chunks_exact(8);
    let mut b_chunks = b.chunks_exact(8);
    for (ca, cb) in (&mut a_chunks).zip(&mut b_chunks) {
        if ca != cb {
            for (ba, bb) in ca.iter().zip(cb.iter()) {
                if ba != bb {
                    return matched;
                }
                matched = matched.saturating_add(1);
            }
            return matched;
        }
        matched = matched.saturating_add(8);
    }
    for (ba, bb) in a_chunks.remainder().iter().zip(b_chunks.remainder().iter()) {
        if ba != bb {
            break;
        }
        matched = matched.saturating_add(1);
    }
    matched
}

fn emit_copy(wire: &mut Vec<u8>, basis_cursor: usize, match_b: usize, match_len: usize) {
    let len_u64 = match_len as u64;
    if match_b == basis_cursor {
        wire.push(OP_COPY_CURSOR);
        encode_uvarint(len_u64, wire);
        return;
    }

    let delta = (match_b as i64).wrapping_sub(basis_cursor as i64);
    let abs_u64 = match_b as u64;
    if svarint_encoded_len(delta) <= uvarint_encoded_len(abs_u64) {
        wire.push(OP_COPY_REL);
        encode_svarint(delta, wire);
        encode_uvarint(len_u64, wire);
    } else {
        wire.push(OP_COPY_ABS);
        encode_uvarint(abs_u64, wire);
        encode_uvarint(len_u64, wire);
    }
}

fn emit_literal(wire: &mut Vec<u8>, bytes: &[u8]) {
    debug_assert!(!bytes.is_empty());
    wire.push(OP_LITERAL);
    encode_uvarint(bytes.len() as u64, wire);
    wire.extend_from_slice(bytes);
}

fn emit_replace(wire: &mut Vec<u8>, bytes: &[u8]) {
    debug_assert!(!bytes.is_empty());
    wire.push(OP_REPLACE);
    encode_uvarint(bytes.len() as u64, wire);
    wire.extend_from_slice(bytes);
}

fn write_header(
    wire: &mut Vec<u8>,
    basis_len: u64,
    target_len: u64,
    basis_blake3: &[u8; 32],
    target_blake3: &[u8; 32],
) {
    wire.extend_from_slice(&BINARY_DELTA_MAGIC);
    wire.push(BINARY_DELTA_VERSION_V1);
    wire.push(0); // flags
    wire.extend_from_slice(&[0, 0]); // reserved
    wire.extend_from_slice(&basis_len.to_le_bytes());
    wire.extend_from_slice(&target_len.to_le_bytes());
    wire.extend_from_slice(basis_blake3);
    wire.extend_from_slice(target_blake3);
    debug_assert_eq!(wire.len(), BINARY_DELTA_HEADER_BYTES);
}

fn encode_uvarint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn encode_svarint(value: i64, out: &mut Vec<u8>) {
    let zigzag = ((value << 1) ^ (value >> 63)) as u64;
    encode_uvarint(zigzag, out);
}

const fn uvarint_encoded_len(mut value: u64) -> usize {
    let mut len = 1usize;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

const fn svarint_encoded_len(value: i64) -> usize {
    let zigzag = ((value << 1) ^ (value >> 63)) as u64;
    uvarint_encoded_len(zigzag)
}

fn decode_uvarint(input: &[u8], cursor: &mut usize) -> Result<u64, BinaryDeltaError> {
    let mut result = 0u64;
    let mut shift = 0u32;
    for step in 0..10usize {
        let byte = *input.get(*cursor).ok_or(BinaryDeltaError::TruncatedStream)?;
        *cursor = cursor.saturating_add(1);
        let low = u64::from(byte & 0x7F);
        let is_last = (byte & 0x80) == 0;
        if step == 9 && (!is_last || low > 1) {
            return Err(BinaryDeltaError::VarintOverflow);
        }
        if step > 0 && is_last && low == 0 {
            return Err(BinaryDeltaError::NonCanonicalVarint);
        }
        result |= low << shift;
        if is_last {
            return Ok(result);
        }
        shift = shift.saturating_add(7);
    }
    Err(BinaryDeltaError::VarintOverflow)
}

fn decode_svarint(input: &[u8], cursor: &mut usize) -> Result<i64, BinaryDeltaError> {
    let zigzag = decode_uvarint(input, cursor)?;
    let decoded = ((zigzag >> 1) as i64) ^ -((zigzag & 1) as i64);
    Ok(decoded)
}

fn read_u64_le(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

fn read_digest_32(bytes: &[u8]) -> [u8; 32] {
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&bytes[..32]);
    digest
}

fn compute_savings_bps(target_bytes: u64, wire_bytes: u64) -> u16 {
    if target_bytes == 0 || wire_bytes >= target_bytes {
        return 0;
    }
    let saved = target_bytes.saturating_sub(wire_bytes);
    let bps = (u128::from(saved) * u128::from(BASIS_POINTS_SCALE)) / u128::from(target_bytes);
    u16::try_from(bps).unwrap_or(10_000).min(10_000)
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeSet;
    use alloc::vec;

    use super::*;
    use crate::fastcdc::FastCdcConfig;
    use crate::fastcdc::chunk_bytes_fastcdc;
    use crate::fastcdc::plan_missing_chunks;

    /// Deterministic xorshift64* PRNG for reproducible synthetic ELF binaries.
    fn synthetic_elf_payload(size_bytes: usize, seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(size_bytes);
        // ELF64 magic header prefix.
        let elf_header = [
            0x7F, b'E', b'L', b'F', 0x02, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        out.extend_from_slice(&elf_header[..elf_header.len().min(size_bytes)]);

        let mut state = seed;
        while out.len() < size_bytes {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let word = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
            let bytes = word.to_le_bytes();
            let remain = size_bytes.saturating_sub(out.len());
            out.extend_from_slice(&bytes[..remain.min(8)]);
        }
        out
    }

    /// Simulates a real static musl ELF rebuild where a small function is
    /// inserted near the beginning of `.text`, shifting all subsequent code by
    /// `+insert_len` bytes AND mutating scattered 4-byte `call rel32` /
    /// RIP-relative displacements every `reloc_stride` bytes after the
    /// insertion point.
    fn simulate_elf_function_insertion(
        basis: &[u8],
        insert_offset: usize,
        insert_len: usize,
        reloc_stride: usize,
    ) -> Vec<u8> {
        let mut target = Vec::with_capacity(basis.len().saturating_add(insert_len));
        target.extend_from_slice(&basis[..insert_offset]);

        // Inserted function machine code.
        for i in 0..insert_len {
            target.push(((i.wrapping_mul(73).wrapping_add(0x55)) & 0xFF) as u8);
        }

        target.extend_from_slice(&basis[insert_offset..]);

        // Patch scattered 4-byte relative displacements after the insertion
        // point so almost every 16 KiB FastCDC chunk changes its digest.
        let shift_i32 = insert_len as i32;
        let mut pos = insert_offset.saturating_add(insert_len).saturating_add(64);
        while pos.saturating_add(4) <= target.len() {
            let old_rel = i32::from_le_bytes([target[pos], target[pos + 1], target[pos + 2], target[pos + 3]]);
            let new_rel = old_rel.wrapping_add(shift_i32);
            target[pos..pos + 4].copy_from_slice(&new_rel.to_le_bytes());
            pos = pos.saturating_add(reloc_stride);
        }
        target
    }

    #[test]
    fn shifted_elf_binary_achieves_over_70_pct_wire_reduction_while_fastcdc_misses() {
        // 2 MiB synthetic static ELF binary with a 256-byte function insertion
        // at 256 KiB and a shifted 4-byte rel32 displacement every 2 KiB.
        const ELF_SIZE: usize = 2 * 1024 * 1024;
        const INSERT_OFFSET: usize = 256 * 1024;
        const INSERT_LEN: usize = 256;
        const RELOC_STRIDE: usize = 2048;

        let basis = synthetic_elf_payload(ELF_SIZE, 0xCAFE_BABE_1234_5678);
        let target = simulate_elf_function_insertion(&basis, INSERT_OFFSET, INSERT_LEN, RELOC_STRIDE);

        // Baseline: 16 KiB FastCDC loses almost all chunks after INSERT_OFFSET.
        let basis_recipe =
            chunk_bytes_fastcdc(&basis, FastCdcConfig::DEFAULT_16K).expect("FastCDC basis chunking must succeed");
        let target_recipe =
            chunk_bytes_fastcdc(&target, FastCdcConfig::DEFAULT_16K).expect("FastCDC target chunking must succeed");
        let basis_digests = basis_recipe.chunks.iter().map(|c| c.blake3_digest).collect::<BTreeSet<_>>();
        let fastcdc_plan = plan_missing_chunks(&target_recipe, &basis_digests);
        let fastcdc_savings_bps = fastcdc_plan.bandwidth_savings_bps;
        assert!(
            fastcdc_savings_bps < 1_500,
            "expected FastCDC savings < 15% on shifted ELF with rel32 mutations, got {} bps",
            fastcdc_savings_bps
        );

        // New binary delta codec: must achieve >= 70% wire reduction (7000 bps)
        // and reconstruct bit-identically with verified BLAKE3.
        let encoded = encode_binary_delta(&basis, &target, BinaryDeltaConfig::DEFAULT_ELF)
            .expect("binary delta encode must succeed");
        assert!(
            encoded.stats.bandwidth_savings_bps >= 7_000,
            "expected >= 70% wire reduction (7000 bps), got {} bps (wire={} vs target={})",
            encoded.stats.bandwidth_savings_bps,
            encoded.stats.wire_bytes,
            encoded.stats.target_bytes
        );

        // Determinism: encoding twice produces bit-identical wire bytes.
        let encoded_again =
            encode_binary_delta(&basis, &target, BinaryDeltaConfig::DEFAULT_ELF).expect("second encode must succeed");
        assert_eq!(encoded.wire_bytes, encoded_again.wire_bytes);

        // Decode + verify fail-closed.
        let (reconstructed, witness) = decode_and_verify_binary_delta(&basis, &encoded.wire_bytes, target.len() as u64)
            .expect("binary delta decode must verify");
        assert_eq!(reconstructed, target);
        assert_eq!(witness.basis_blake3(), *blake3::hash(&basis).as_bytes());
        assert_eq!(witness.target_blake3(), *blake3::hash(&target).as_bytes());
        assert_eq!(witness.stats(), encoded.stats);
        assert!(witness.bandwidth_savings_bps() >= 9_000);
        std::eprintln!(
            "[binary_delta 2MiB shifted ELF + 2KiB rel32] fastcdc_savings={} bps ({:.2}%), binary_delta_savings={} bps ({:.2}%), wire={}B / target={}B",
            fastcdc_savings_bps,
            fastcdc_savings_bps as f64 / 100.0,
            encoded.stats.bandwidth_savings_bps,
            encoded.stats.bandwidth_savings_bps as f64 / 100.0,
            encoded.stats.wire_bytes,
            encoded.stats.target_bytes,
        );
    }

    #[test]
    fn dense_rel32_mutations_every_64_bytes_still_exceed_70_pct_wire_reduction() {
        // Stress test: 1 MiB ELF with a 192-byte insertion AND a 4-byte rel32
        // displacement mutated every 64 bytes (6.25% of all bytes mutated!).
        const ELF_SIZE: usize = 1024 * 1024;
        let basis = synthetic_elf_payload(ELF_SIZE, 0xDEAD_BEEF_9988_7766);
        let target = simulate_elf_function_insertion(&basis, 64 * 1024, 192, 64);

        let encoded = encode_binary_delta(&basis, &target, BinaryDeltaConfig::DEFAULT_ELF)
            .expect("dense rel32 encode must succeed");
        assert!(
            encoded.stats.bandwidth_savings_bps >= 7_000,
            "expected >= 70% savings even with dense rel32 mutations every 64B, got {} bps (wire={} vs target={})",
            encoded.stats.bandwidth_savings_bps,
            encoded.stats.wire_bytes,
            encoded.stats.target_bytes
        );

        let (reconstructed, witness) = decode_and_verify_binary_delta(&basis, &encoded.wire_bytes, target.len() as u64)
            .expect("dense rel32 decode must verify");
        assert_eq!(reconstructed, target);
        assert_eq!(witness.target_blake3(), *blake3::hash(&target).as_bytes());
        std::eprintln!(
            "[binary_delta 1MiB shifted ELF + 64B dense rel32] binary_delta_savings={} bps ({:.2}%), wire={}B / target={}B",
            encoded.stats.bandwidth_savings_bps,
            encoded.stats.bandwidth_savings_bps as f64 / 100.0,
            encoded.stats.wire_bytes,
            encoded.stats.target_bytes,
        );
    }

    #[test]
    fn reordered_functions_and_edge_cases_roundtrip_bit_identically() {
        // Empty -> empty, empty -> non-empty, non-empty -> empty, identical.
        for (basis, target) in [
            (vec![], vec![]),
            (vec![], b"fresh-payload-bytes".to_vec()),
            (b"old-basis-bytes".to_vec(), vec![]),
            (synthetic_elf_payload(4096, 11), synthetic_elf_payload(4096, 11)),
        ] {
            let encoded = encode_binary_delta(&basis, &target, BinaryDeltaConfig::DEFAULT_ELF)
                .expect("edge-case encode must succeed");
            let (reconstructed, witness) =
                decode_and_verify_binary_delta(&basis, &encoded.wire_bytes, target.len() as u64)
                    .expect("edge-case decode must succeed");
            assert_eq!(reconstructed, target);
            assert_eq!(witness.target_blake3(), *blake3::hash(&target).as_bytes());
        }

        // Reordered 64 KiB sections (swap first half and second half).
        let basis = synthetic_elf_payload(128 * 1024, 0x1122_3344_5566_7788);
        let mut target = Vec::with_capacity(basis.len());
        target.extend_from_slice(&basis[64 * 1024..]);
        target.extend_from_slice(&basis[..64 * 1024]);

        let encoded = encode_binary_delta(&basis, &target, BinaryDeltaConfig::HIGH_RATIO_ELF)
            .expect("reordered sections encode must succeed");
        assert!(encoded.stats.bandwidth_savings_bps >= 9_900);
        let (reconstructed, _) = decode_and_verify_binary_delta(&basis, &encoded.wire_bytes, target.len() as u64)
            .expect("reordered sections decode must succeed");
        assert_eq!(reconstructed, target);
    }

    #[test]
    fn tamper_rejection_and_wrong_basis_fail_closed() {
        let basis = synthetic_elf_payload(64 * 1024, 0xAAAA_BBBB_CCCC_DDDD);
        let target = simulate_elf_function_insertion(&basis, 8192, 128, 1024);
        let encoded =
            encode_binary_delta(&basis, &target, BinaryDeltaConfig::DEFAULT_ELF).expect("encode must succeed");

        // 1. Any 1-bit flip in header, opcode stream, or trailer fails closed.
        for flip_pos in [
            0usize,
            4,
            16,
            40,
            BINARY_DELTA_HEADER_BYTES,
            encoded.wire_bytes.len() - 1,
        ] {
            let mut tampered = encoded.wire_bytes.clone();
            tampered[flip_pos] ^= 0x01;
            let err = decode_and_verify_binary_delta(&basis, &tampered, target.len() as u64)
                .expect_err("tampered wire byte must fail closed");
            assert!(
                matches!(err, BinaryDeltaError::PatchIntegrityMismatch { .. }),
                "expected PatchIntegrityMismatch at pos {flip_pos}, got {err:?}"
            );
        }

        // 2. Wrong basis (same length, 1 bit flipped) fails closed with BasisDigestMismatch.
        let mut wrong_basis = basis.clone();
        wrong_basis[1234] ^= 0x80;
        let err = decode_and_verify_binary_delta(&wrong_basis, &encoded.wire_bytes, target.len() as u64)
            .expect_err("wrong basis must fail closed");
        assert!(matches!(err, BinaryDeltaError::BasisDigestMismatch { .. }));

        // 3. Wrong basis length fails closed with BasisLengthMismatch.
        let err = decode_and_verify_binary_delta(&basis[..basis.len() - 1], &encoded.wire_bytes, target.len() as u64)
            .expect_err("truncated basis must fail closed");
        assert!(matches!(err, BinaryDeltaError::BasisLengthMismatch { .. }));

        // 4. Target budget exceeded fails closed before allocation.
        let err = decode_and_verify_binary_delta(&basis, &encoded.wire_bytes, (target.len() - 1) as u64)
            .expect_err("target exceeding budget must fail closed");
        assert!(matches!(err, BinaryDeltaError::TargetBudgetExceeded { .. }));

        // 5. Re-signed malicious stream with corrupted target digest fails TargetDigestMismatch.
        let mut forged = encoded.wire_bytes[..encoded.wire_bytes.len() - BINARY_DELTA_TRAILER_BYTES].to_vec();
        forged[56] ^= 0xFF; // flip target_blake3
        let new_trailer = *blake3::hash(&forged).as_bytes();
        forged.extend_from_slice(&new_trailer);
        let err = decode_and_verify_binary_delta(&basis, &forged, target.len() as u64)
            .expect_err("forged target digest must fail closed");
        assert!(matches!(err, BinaryDeltaError::TargetDigestMismatch { .. }));

        // 6. Re-signed malicious stream with non-canonical varint fails closed.
        let mut bad_varint = Vec::new();
        write_header(
            &mut bad_varint,
            basis.len() as u64,
            4,
            blake3::hash(&basis).as_bytes(),
            blake3::hash(&basis[..4]).as_bytes(),
        );
        bad_varint.push(OP_COPY_CURSOR);
        bad_varint.extend_from_slice(&[0x84, 0x00]); // non-canonical varint for 4
        let trailer = *blake3::hash(&bad_varint).as_bytes();
        bad_varint.extend_from_slice(&trailer);
        let err =
            decode_and_verify_binary_delta(&basis, &bad_varint, 64).expect_err("non-canonical varint must fail closed");
        assert_eq!(err, BinaryDeltaError::NonCanonicalVarint);

        // 7. Re-signed malicious stream with out-of-bounds copy fails closed.
        let mut oob = Vec::new();
        write_header(&mut oob, basis.len() as u64, 8, blake3::hash(&basis).as_bytes(), &[0u8; 32]);
        oob.push(OP_COPY_ABS);
        encode_uvarint(basis.len() as u64, &mut oob);
        encode_uvarint(8, &mut oob);
        let trailer = *blake3::hash(&oob).as_bytes();
        oob.extend_from_slice(&trailer);
        let err = decode_and_verify_binary_delta(&basis, &oob, 64).expect_err("out-of-bounds copy must fail closed");
        assert!(matches!(err, BinaryDeltaError::CopyOutOfBounds { .. }));
    }

    #[test]
    fn varint_roundtrip_and_config_validation_are_fail_closed() {
        for value in [0u64, 1, 127, 128, 16_384, u32::MAX as u64, u64::MAX] {
            let mut buf = Vec::new();
            encode_uvarint(value, &mut buf);
            assert_eq!(buf.len(), uvarint_encoded_len(value));
            let mut cursor = 0;
            let decoded = decode_uvarint(&buf, &mut cursor).expect("uvarint decode");
            assert_eq!(decoded, value);
            assert_eq!(cursor, buf.len());
        }

        for value in [
            0i64,
            1,
            -1,
            63,
            -64,
            64,
            -65,
            i32::MIN as i64,
            i32::MAX as i64,
            i64::MIN,
            i64::MAX,
        ] {
            let mut buf = Vec::new();
            encode_svarint(value, &mut buf);
            assert_eq!(buf.len(), svarint_encoded_len(value));
            let mut cursor = 0;
            let decoded = decode_svarint(&buf, &mut cursor).expect("svarint decode");
            assert_eq!(decoded, value);
            assert_eq!(cursor, buf.len());
        }

        let bad_cfg = BinaryDeltaConfig {
            anchor_len: 16,
            min_match_len: 8,
            ..BinaryDeltaConfig::DEFAULT_ELF
        };
        assert!(matches!(bad_cfg.validate(), Err(BinaryDeltaError::InvalidConfig { .. })));
    }
}
