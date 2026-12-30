#![forbid(unsafe_code)]

//! Std-facing binary/ELF delta codec adapter and strategy selector around
//! `crunch_delta_core::binary_delta`.
//!
//! Wires the instruction-shift-resilient binary delta codec alongside FastCDC
//! so callers can either explicitly request [`DeltaCodec::BinaryDelta`] /
//! [`DeltaCodec::FastCdc`] or use [`DeltaCodec::Auto`], which automatically
//! selects `BinaryDelta` when payloads begin with the ELF magic header
//! (`\x7fELF`).

use crunch_delta_core::BINARY_DELTA_HEADER_BYTES;
use crunch_delta_core::BINARY_DELTA_MAGIC;
use crunch_delta_core::BINARY_DELTA_MIN_WIRE_BYTES;
use crunch_delta_core::BINARY_DELTA_TRAILER_BYTES;
use crunch_delta_core::BINARY_DELTA_VERSION_V1;
use crunch_delta_core::BinaryDeltaConfig;
use crunch_delta_core::BinaryDeltaError;
use crunch_delta_core::BinaryDeltaHeader;
use crunch_delta_core::BinaryDeltaStats;
use crunch_delta_core::ChunkDeltaStats;
use crunch_delta_core::EncodedBinaryDelta;
use crunch_delta_core::FastCdcConfig;
use crunch_delta_core::FastCdcConfigError;
use crunch_delta_core::MAX_BINARY_DELTA_PAYLOAD_BYTES;
use crunch_delta_core::VerifiedBinaryDelta;
use crunch_delta_core::decode_and_verify_binary_delta;
use crunch_delta_core::encode_binary_delta;
use crunch_delta_core::inspect_binary_delta_header;
use serde::Deserialize;
use serde::Serialize;

use crate::fastcdc::DeltaVerifyError;
use crate::fastcdc::VerifiedChunkDelta;
use crate::fastcdc::chunk_and_diff_bytes;
use crate::fastcdc::reconstruct_and_verify;

/// Standard 4-byte ELF identification magic (`0x7f, 'E', 'L', 'F'`).
pub const ELF_MAGIC: [u8; 4] = *b"\x7fELF";

/// Returns `true` iff `payload` starts with the standard ELF magic header
/// (`\x7fELF`).
pub fn is_elf_payload(payload: &[u8]) -> bool {
    payload.starts_with(&ELF_MAGIC)
}

/// Requested delta codec strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeltaCodec {
    /// Automatically select [`SelectedDeltaCodec::BinaryDelta`] when both
    /// `base` and `target` begin with [`ELF_MAGIC`], otherwise use
    /// [`SelectedDeltaCodec::FastCdc`].
    #[default]
    Auto,
    /// Always use content-defined chunking (FastCDC + BLAKE3 Merkle verification).
    FastCdc,
    /// Always use the instruction-shift-resilient binary delta codec
    /// (`crunch_delta_core::binary_delta`).
    BinaryDelta,
}

impl DeltaCodec {
    /// Deterministically resolves this strategy against `base` and `target`.
    pub fn resolve(self, base: &[u8], target: &[u8]) -> SelectedDeltaCodec {
        match self {
            Self::FastCdc => SelectedDeltaCodec::FastCdc,
            Self::BinaryDelta => SelectedDeltaCodec::BinaryDelta,
            Self::Auto => {
                if is_elf_payload(base) && is_elf_payload(target) {
                    SelectedDeltaCodec::BinaryDelta
                } else {
                    SelectedDeltaCodec::FastCdc
                }
            }
        }
    }
}

/// Concrete delta codec chosen after resolving [`DeltaCodec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SelectedDeltaCodec {
    FastCdc,
    BinaryDelta,
}

/// Configuration for encoding and verifying deltas across [`DeltaCodec`]
/// strategies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeltaCodecConfig {
    pub codec: DeltaCodec,
    pub fastcdc: FastCdcConfig,
    pub binary_delta: BinaryDeltaConfig,
    pub max_target_bytes: u64,
}

impl DeltaCodecConfig {
    /// Creates a config explicitly pinned to [`DeltaCodec::BinaryDelta`].
    pub const fn binary_delta(binary_delta: BinaryDeltaConfig) -> Self {
        Self {
            codec: DeltaCodec::BinaryDelta,
            fastcdc: FastCdcConfig::DEFAULT_16K,
            binary_delta,
            max_target_bytes: MAX_BINARY_DELTA_PAYLOAD_BYTES as u64,
        }
    }

    /// Creates a config explicitly pinned to [`DeltaCodec::FastCdc`].
    pub const fn fastcdc(fastcdc: FastCdcConfig) -> Self {
        Self {
            codec: DeltaCodec::FastCdc,
            fastcdc,
            binary_delta: BinaryDeltaConfig::DEFAULT_ELF,
            max_target_bytes: MAX_BINARY_DELTA_PAYLOAD_BYTES as u64,
        }
    }

    /// Creates a config using [`DeltaCodec::Auto`] with balanced defaults.
    pub const fn auto_default() -> Self {
        Self {
            codec: DeltaCodec::Auto,
            fastcdc: FastCdcConfig::DEFAULT_16K,
            binary_delta: BinaryDeltaConfig::DEFAULT_ELF,
            max_target_bytes: MAX_BINARY_DELTA_PAYLOAD_BYTES as u64,
        }
    }

    /// Validates all codec parameters fail-closed.
    pub fn validate(&self) -> Result<(), DeltaCodecError> {
        self.fastcdc.validate()?;
        self.binary_delta.validate()?;
        if self.max_target_bytes == 0 || self.max_target_bytes > MAX_BINARY_DELTA_PAYLOAD_BYTES as u64 {
            return Err(DeltaCodecError::InvalidMaxTargetBytes {
                actual: self.max_target_bytes,
                max_bytes: MAX_BINARY_DELTA_PAYLOAD_BYTES as u64,
            });
        }
        Ok(())
    }
}

impl Default for DeltaCodecConfig {
    fn default() -> Self {
        Self::auto_default()
    }
}

/// Fail-closed error returned by [`encode_delta_with_codec`] and
/// [`decode_and_verify_delta_with_codec`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeltaCodecError {
    #[error("invalid FastCDC config: {0}")]
    FastCdcConfig(#[from] FastCdcConfigError),
    #[error("FastCDC delta verification failed: {0}")]
    FastCdcVerify(#[from] DeltaVerifyError),
    #[error("binary delta codec failed: {0}")]
    BinaryDelta(#[from] BinaryDeltaError),
    #[error("max_target_bytes must be within 1..={max_bytes}, got {actual}")]
    InvalidMaxTargetBytes { actual: u64, max_bytes: u64 },
    #[error("target payload exceeds max_target_bytes budget: {actual} > {max_bytes}")]
    TargetBudgetExceeded { actual: u64, max_bytes: u64 },
}

/// Serializable wire container for an encoded binary delta.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerializedBinaryDelta {
    pub wire_bytes: Vec<u8>,
    pub basis_blake3: [u8; 32],
    pub target_blake3: [u8; 32],
    pub basis_bytes: u64,
    pub target_bytes: u64,
    pub bandwidth_savings_bps: u16,
}

impl From<EncodedBinaryDelta> for SerializedBinaryDelta {
    fn from(encoded: EncodedBinaryDelta) -> Self {
        Self {
            wire_bytes: encoded.wire_bytes,
            basis_blake3: encoded.basis_blake3,
            target_blake3: encoded.target_blake3,
            basis_bytes: encoded.stats.basis_bytes,
            target_bytes: encoded.stats.target_bytes,
            bandwidth_savings_bps: encoded.stats.bandwidth_savings_bps,
        }
    }
}

/// Encoded delta payload tagged by the concrete codec that produced it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "codec", rename_all = "kebab-case")]
pub enum EncodedCodecDelta {
    FastCdc(VerifiedChunkDelta),
    BinaryDelta(SerializedBinaryDelta),
}

impl EncodedCodecDelta {
    /// Returns which concrete codec produced this delta.
    pub const fn codec(&self) -> SelectedDeltaCodec {
        match self {
            Self::FastCdc(_) => SelectedDeltaCodec::FastCdc,
            Self::BinaryDelta(_) => SelectedDeltaCodec::BinaryDelta,
        }
    }

    /// Returns the transmitted wire byte count for this delta.
    pub fn wire_bytes(&self) -> u64 {
        match self {
            Self::FastCdc(delta) => delta.stats.transferred_bytes,
            Self::BinaryDelta(delta) => u64::try_from(delta.wire_bytes.len()).unwrap_or(u64::MAX),
        }
    }

    /// Returns the target payload BLAKE3 digest attested by this delta.
    pub const fn target_blake3(&self) -> [u8; 32] {
        match self {
            Self::FastCdc(delta) => delta.expected_root_digest,
            Self::BinaryDelta(delta) => delta.target_blake3,
        }
    }

    /// Returns conservative bandwidth savings in basis points (`0..=10_000`).
    pub const fn bandwidth_savings_bps(&self) -> u16 {
        match self {
            Self::FastCdc(delta) => delta.stats.savings_bps,
            Self::BinaryDelta(delta) => delta.bandwidth_savings_bps,
        }
    }
}

/// Cryptographically verified reconstruction result produced by
/// [`decode_and_verify_delta_with_codec`].
///
/// For `BinaryDelta`, this retains the linear, non-forgeable
/// [`VerifiedBinaryDelta`] witness minted by `crunch_delta_core::binary_delta`.
#[derive(Debug, PartialEq, Eq)]
pub enum VerifiedCodecDelta {
    FastCdc {
        payload: Vec<u8>,
        target_blake3: [u8; 32],
        stats: ChunkDeltaStats,
    },
    BinaryDelta {
        payload: Vec<u8>,
        witness: VerifiedBinaryDelta,
    },
}

impl VerifiedCodecDelta {
    /// Returns the concrete codec that reconstructed and verified this payload.
    pub const fn codec(&self) -> SelectedDeltaCodec {
        match self {
            Self::FastCdc { .. } => SelectedDeltaCodec::FastCdc,
            Self::BinaryDelta { .. } => SelectedDeltaCodec::BinaryDelta,
        }
    }

    /// Returns the verified reconstructed target bytes.
    pub fn payload(&self) -> &[u8] {
        match self {
            Self::FastCdc { payload, .. } | Self::BinaryDelta { payload, .. } => payload,
        }
    }

    /// Consumes this verified result and returns the reconstructed target bytes.
    pub fn into_payload(self) -> Vec<u8> {
        match self {
            Self::FastCdc { payload, .. } | Self::BinaryDelta { payload, .. } => payload,
        }
    }

    /// Returns the verified whole-payload target BLAKE3 digest.
    pub const fn target_blake3(&self) -> [u8; 32] {
        match self {
            Self::FastCdc { target_blake3, .. } => *target_blake3,
            Self::BinaryDelta { witness, .. } => witness.target_blake3(),
        }
    }

    /// Returns conservative bandwidth savings in basis points (`0..=10_000`).
    pub const fn bandwidth_savings_bps(&self) -> u16 {
        match self {
            Self::FastCdc { stats, .. } => stats.savings_bps,
            Self::BinaryDelta { witness, .. } => witness.bandwidth_savings_bps(),
        }
    }

    /// Returns the linear [`VerifiedBinaryDelta`] witness when reconstructed
    /// with [`SelectedDeltaCodec::BinaryDelta`].
    pub const fn binary_witness(&self) -> Option<&VerifiedBinaryDelta> {
        match self {
            Self::FastCdc { .. } => None,
            Self::BinaryDelta { witness, .. } => Some(witness),
        }
    }
}

/// Thin validated handle for encoding, inspecting, and fail-closed decoding of
/// `crunch_delta_core::binary_delta` streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryDeltaCodec {
    config: BinaryDeltaConfig,
}

impl BinaryDeltaCodec {
    /// Creates a validated [`BinaryDeltaCodec`] fail-closed.
    pub fn new(config: BinaryDeltaConfig) -> Result<Self, BinaryDeltaError> {
        config.validate()?;
        Ok(Self { config })
    }

    /// Creates a codec tuned for static ELF binaries (`BinaryDeltaConfig::DEFAULT_ELF`).
    pub const fn default_elf() -> Self {
        Self {
            config: BinaryDeltaConfig::DEFAULT_ELF,
        }
    }

    /// Creates a high-ratio codec with finer anchor indexing (`BinaryDeltaConfig::HIGH_RATIO_ELF`).
    pub const fn high_ratio_elf() -> Self {
        Self {
            config: BinaryDeltaConfig::HIGH_RATIO_ELF,
        }
    }

    /// Returns the validated [`BinaryDeltaConfig`].
    pub const fn config(&self) -> BinaryDeltaConfig {
        self.config
    }

    /// Deterministically encodes a fail-closed binary delta transforming `base`
    /// into `target`.
    pub fn encode(&self, base: &[u8], target: &[u8]) -> Result<EncodedBinaryDelta, BinaryDeltaError> {
        encode_binary_delta(base, target, self.config)
    }

    /// Inspects and integrity-verifies the binary delta wire header without
    /// requiring the basis payload.
    pub fn inspect_header(&self, wire_delta: &[u8]) -> Result<BinaryDeltaHeader, BinaryDeltaError> {
        inspect_binary_delta_header(wire_delta)
    }

    /// Reconstructs `target` from `base` and `wire_delta`, enforcing patch
    /// integrity, basis digest, target budget, canonical opcode framing, exact
    /// length, and whole-payload BLAKE3 verification before minting a linear
    /// [`VerifiedBinaryDelta`] witness.
    pub fn decode_and_verify(
        &self,
        base: &[u8],
        wire_delta: &[u8],
        max_target_bytes: u64,
    ) -> Result<(Vec<u8>, VerifiedBinaryDelta), BinaryDeltaError> {
        decode_and_verify_binary_delta(base, wire_delta, max_target_bytes)
    }
}

impl Default for BinaryDeltaCodec {
    fn default() -> Self {
        Self::default_elf()
    }
}

/// Encodes a delta between `base` and `target` using the strategy specified in
/// `config`.
pub fn encode_delta_with_codec(
    base: &[u8],
    target: &[u8],
    config: DeltaCodecConfig,
) -> Result<EncodedCodecDelta, DeltaCodecError> {
    config.validate()?;
    let target_len = u64::try_from(target.len()).unwrap_or(u64::MAX);
    if target_len > config.max_target_bytes {
        return Err(DeltaCodecError::TargetBudgetExceeded {
            actual: target_len,
            max_bytes: config.max_target_bytes,
        });
    }

    match config.codec.resolve(base, target) {
        SelectedDeltaCodec::FastCdc => {
            let delta = chunk_and_diff_bytes(base, target, config.fastcdc)?;
            Ok(EncodedCodecDelta::FastCdc(delta))
        }
        SelectedDeltaCodec::BinaryDelta => {
            let encoded = encode_binary_delta(base, target, config.binary_delta)?;
            Ok(EncodedCodecDelta::BinaryDelta(encoded.into()))
        }
    }
}

/// Fail-closed decoder and verifier for an [`EncodedCodecDelta`].
pub fn decode_and_verify_delta_with_codec(
    base: &[u8],
    delta: &EncodedCodecDelta,
    max_target_bytes: u64,
) -> Result<VerifiedCodecDelta, DeltaCodecError> {
    if max_target_bytes == 0 || max_target_bytes > MAX_BINARY_DELTA_PAYLOAD_BYTES as u64 {
        return Err(DeltaCodecError::InvalidMaxTargetBytes {
            actual: max_target_bytes,
            max_bytes: MAX_BINARY_DELTA_PAYLOAD_BYTES as u64,
        });
    }

    match delta {
        EncodedCodecDelta::FastCdc(chunk_delta) => {
            let declared = u64::try_from(chunk_delta.expected_total_bytes).unwrap_or(u64::MAX);
            if declared > max_target_bytes {
                return Err(DeltaCodecError::TargetBudgetExceeded {
                    actual: declared,
                    max_bytes: max_target_bytes,
                });
            }
            let payload = reconstruct_and_verify(base, chunk_delta)?;
            Ok(VerifiedCodecDelta::FastCdc {
                payload,
                target_blake3: chunk_delta.expected_root_digest,
                stats: chunk_delta.stats,
            })
        }
        EncodedCodecDelta::BinaryDelta(binary_delta) => {
            let (payload, witness) = decode_and_verify_binary_delta(base, &binary_delta.wire_bytes, max_target_bytes)?;
            Ok(VerifiedCodecDelta::BinaryDelta { payload, witness })
        }
    }
}

/// Re-exported wire constants for callers inspecting binary delta framing.
pub const WIRE_MAGIC: [u8; 4] = BINARY_DELTA_MAGIC;
pub const WIRE_VERSION_V1: u8 = BINARY_DELTA_VERSION_V1;
pub const WIRE_HEADER_BYTES: usize = BINARY_DELTA_HEADER_BYTES;
pub const WIRE_TRAILER_BYTES: usize = BINARY_DELTA_TRAILER_BYTES;
pub const WIRE_MIN_BYTES: usize = BINARY_DELTA_MIN_WIRE_BYTES;
pub type CoreBinaryDeltaStats = BinaryDeltaStats;

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic PRNG for realistic high-entropy ELF code/rodata sections.
    fn xorshift64(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    /// Synthesizes a realistic 256 KiB static ELF64 payload with `\x7fELF`
    /// header and a `.text` section containing periodic x86-64 `call rel32`
    /// (`0xe8 <i32>`) instructions every 512 bytes, then builds a shifted
    /// version where a 24-byte instruction sequence is inserted near the start
    /// of `.text` and every subsequent `call rel32` displacement is adjusted
    /// by `-24` (invalidating every downstream FastCDC chunk).
    fn build_shifted_elf_pair() -> (Vec<u8>, Vec<u8>) {
        const TOTAL_BYTES: usize = 262_144; // 256 KiB
        const TEXT_START: usize = 4096;
        const INSERT_AT: usize = TEXT_START + 256;
        const CALL_STRIDE: usize = 512;
        const INSERTION: [u8; 24] = [
            0x55, 0x48, 0x89, 0xe5, 0x48, 0x83, 0xec, 0x10, 0xbf, 0x2a, 0x00, 0x00, 0x00, 0xe8, 0x11, 0x22, 0x33, 0x44,
            0x48, 0x83, 0xc4, 0x10, 0x5d, 0xc3,
        ];

        let mut base = vec![0u8; TOTAL_BYTES];
        // Minimal ELF64 little-endian x86-64 executable header prefix.
        base[0..4].copy_from_slice(&ELF_MAGIC);
        base[4] = 2; // ELFCLASS64
        base[5] = 1; // ELFDATA2LSB
        base[6] = 1; // EV_CURRENT
        base[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        base[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64

        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        for chunk in base[64..].chunks_exact_mut(8) {
            chunk.copy_from_slice(&xorshift64(&mut rng).to_le_bytes());
        }

        // Plant deterministic `call rel32` sites throughout `.text`.
        let mut offset = TEXT_START + CALL_STRIDE;
        while offset + 5 <= TOTAL_BYTES {
            base[offset] = 0xe8;
            let rel32 = (0x0001_0000i32).wrapping_sub(offset as i32);
            base[offset + 1..offset + 5].copy_from_slice(&rel32.to_le_bytes());
            offset += CALL_STRIDE;
        }

        // Build shifted target: insert 24 bytes near start of `.text` and
        // update all subsequent relative call displacements by -24.
        let mut target = Vec::with_capacity(base.len() + INSERTION.len());
        target.extend_from_slice(&base[..INSERT_AT]);
        target.extend_from_slice(&INSERTION);
        target.extend_from_slice(&base[INSERT_AT..]);

        let mut shifted_offset = TEXT_START + CALL_STRIDE + INSERTION.len();
        while shifted_offset + 5 <= target.len() {
            debug_assert_eq!(target[shifted_offset], 0xe8);
            let old_rel = i32::from_le_bytes([
                target[shifted_offset + 1],
                target[shifted_offset + 2],
                target[shifted_offset + 3],
                target[shifted_offset + 4],
            ]);
            let new_rel = old_rel.wrapping_sub(INSERTION.len() as i32);
            target[shifted_offset + 1..shifted_offset + 5].copy_from_slice(&new_rel.to_le_bytes());
            shifted_offset += CALL_STRIDE;
        }

        (base, target)
    }

    #[test]
    fn auto_codec_selects_binary_delta_for_elf_and_fastcdc_for_non_elf() {
        let elf_a = b"\x7fELF\x02\x01\x01\x00payload-a";
        let elf_b = b"\x7fELF\x02\x01\x01\x00payload-b";
        let text_a = b"plain non-elf source file a";
        let text_b = b"plain non-elf source file b";

        assert!(is_elf_payload(elf_a));
        assert!(!is_elf_payload(text_a));
        assert_eq!(DeltaCodec::Auto.resolve(elf_a, elf_b), SelectedDeltaCodec::BinaryDelta);
        assert_eq!(DeltaCodec::Auto.resolve(text_a, text_b), SelectedDeltaCodec::FastCdc);
        assert_eq!(DeltaCodec::Auto.resolve(elf_a, text_b), SelectedDeltaCodec::FastCdc);
        assert_eq!(DeltaCodec::BinaryDelta.resolve(text_a, text_b), SelectedDeltaCodec::BinaryDelta);
        assert_eq!(DeltaCodec::FastCdc.resolve(elf_a, elf_b), SelectedDeltaCodec::FastCdc);
    }

    #[test]
    fn explicit_binary_delta_codec_roundtrips_with_verified_witness() {
        let base = b"hello world -- repeated deterministic basis content 0123456789abcdef".repeat(64);
        let mut target = base.clone();
        target.splice(32..32, b"INSERTED_BYTES".iter().copied());

        let config = DeltaCodecConfig::binary_delta(BinaryDeltaConfig::DEFAULT_ELF);
        let encoded = encode_delta_with_codec(&base, &target, config).expect("encode binary delta");
        assert_eq!(encoded.codec(), SelectedDeltaCodec::BinaryDelta);

        let verified = decode_and_verify_delta_with_codec(&base, &encoded, config.max_target_bytes)
            .expect("decode and verify binary delta");
        assert_eq!(verified.codec(), SelectedDeltaCodec::BinaryDelta);
        assert_eq!(verified.payload(), target.as_slice());

        let witness = verified.binary_witness().expect("must retain linear VerifiedBinaryDelta witness");
        assert_eq!(witness.basis_blake3(), *blake3::hash(&base).as_bytes());
        assert_eq!(witness.target_blake3(), *blake3::hash(&target).as_bytes());
        assert_eq!(witness.stats().target_bytes, target.len() as u64);
        assert!(witness.bandwidth_savings_bps() > 9_000);
    }

    #[test]
    fn binary_delta_tamper_and_wrong_basis_fail_closed() {
        let base = b"\x7fELF\x02\x01\x01\x00".iter().copied().chain(vec![0x90u8; 4096]).collect::<Vec<_>>();
        let mut target = base.clone();
        target[1024] ^= 0xff;

        let config = DeltaCodecConfig::auto_default();
        let mut encoded = encode_delta_with_codec(&base, &target, config).expect("encode");
        assert_eq!(encoded.codec(), SelectedDeltaCodec::BinaryDelta);

        // Wrong basis must fail closed with BasisDigestMismatch.
        let mut wrong_base = base.clone();
        wrong_base[64] ^= 0x01;
        let wrong_basis_err = decode_and_verify_delta_with_codec(&wrong_base, &encoded, config.max_target_bytes)
            .expect_err("wrong basis must fail closed");
        assert!(matches!(
            wrong_basis_err,
            DeltaCodecError::BinaryDelta(BinaryDeltaError::BasisDigestMismatch { .. })
        ));

        // 1-byte wire tamper must fail closed with PatchIntegrityMismatch.
        if let EncodedCodecDelta::BinaryDelta(ref mut binary) = encoded {
            binary.wire_bytes[BINARY_DELTA_HEADER_BYTES] ^= 0x01;
        }
        let tamper_err = decode_and_verify_delta_with_codec(&base, &encoded, config.max_target_bytes)
            .expect_err("tampered wire payload must fail closed");
        assert!(matches!(tamper_err, DeltaCodecError::BinaryDelta(BinaryDeltaError::PatchIntegrityMismatch { .. })));
    }

    #[test]
    fn shifted_elf_payload_achieves_over_90_percent_wire_reduction_vs_fastcdc() {
        let (base_elf, shifted_elf) = build_shifted_elf_pair();

        // Auto codec selects BinaryDelta for `\x7fELF` payloads.
        let auto_config = DeltaCodecConfig::auto_default();
        let binary_encoded =
            encode_delta_with_codec(&base_elf, &shifted_elf, auto_config).expect("encode auto binary delta");
        assert_eq!(binary_encoded.codec(), SelectedDeltaCodec::BinaryDelta);

        let binary_verified =
            decode_and_verify_delta_with_codec(&base_elf, &binary_encoded, auto_config.max_target_bytes)
                .expect("verify binary delta roundtrip");
        assert_eq!(binary_verified.payload(), shifted_elf.as_slice());
        let witness = binary_verified.binary_witness().expect("VerifiedBinaryDelta witness present");
        assert_eq!(witness.target_blake3(), *blake3::hash(&shifted_elf).as_bytes());

        // Compare directly against FastCDC on the exact same shifted ELF pair.
        let fastcdc_config = DeltaCodecConfig::fastcdc(FastCdcConfig::DEFAULT_16K);
        let fastcdc_encoded =
            encode_delta_with_codec(&base_elf, &shifted_elf, fastcdc_config).expect("encode fastcdc delta");
        assert_eq!(fastcdc_encoded.codec(), SelectedDeltaCodec::FastCdc);

        let fastcdc_verified =
            decode_and_verify_delta_with_codec(&base_elf, &fastcdc_encoded, fastcdc_config.max_target_bytes)
                .expect("verify fastcdc roundtrip");
        assert_eq!(fastcdc_verified.payload(), shifted_elf.as_slice());

        let binary_wire = binary_encoded.wire_bytes();
        let fastcdc_wire = fastcdc_encoded.wire_bytes();
        let target_bytes = shifted_elf.len() as u64;

        // BinaryDelta achieves >90% wire reduction against both raw target and FastCDC.
        let reduction_vs_fastcdc_bps = fastcdc_wire
            .saturating_sub(binary_wire)
            .saturating_mul(10_000)
            .checked_div(fastcdc_wire)
            .unwrap_or(0);

        println!(
            "shifted_elf_delta_measurement: target_bytes={target_bytes} binary_wire_bytes={binary_wire} fastcdc_wire_bytes={fastcdc_wire} savings_vs_target_bps={} reduction_vs_fastcdc_bps={reduction_vs_fastcdc_bps}",
            binary_encoded.bandwidth_savings_bps()
        );

        assert!(
            binary_encoded.bandwidth_savings_bps() > 9_000,
            "expected >90% savings vs target ({target_bytes} B), got {} bps (binary_wire={binary_wire} B)",
            binary_encoded.bandwidth_savings_bps()
        );
        assert!(
            reduction_vs_fastcdc_bps > 9_000,
            "expected >90% wire reduction vs FastCDC (fastcdc={fastcdc_wire} B, binary={binary_wire} B, reduction={reduction_vs_fastcdc_bps} bps)"
        );
    }
}
