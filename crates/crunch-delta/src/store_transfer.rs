#![forbid(unsafe_code)]

//! Store-layer FastCDC verified chunk delta transfer adapter.
//!
//! Bridges `crunch_delta::fastcdc` content-defined chunking and fail-closed
//! BLAKE3/Merkle reconstruction with `crunch_store` artifact payloads and
//! [`crunch_store::TransferObjectStore`] blob readers.

use crunch_delta_core::FastCdcConfig;
use crunch_delta_core::FastCdcConfigError;
use crunch_store::TransferObjectStore;
use serde::Deserialize;
use serde::Serialize;
use snix_castore::B3Digest;
use tokio::io::AsyncReadExt;

use crate::fastcdc::DeltaVerifyError;
use crate::fastcdc::FastCdcChunker;
use crate::fastcdc::VerifiedChunkDelta;
use crate::fastcdc::chunk_and_diff_bytes;
use crate::fastcdc::reconstruct_and_verify;

/// Default upper bound for a single store artifact payload transferred via
/// [`FastCdcStoreTransfer`] (64 MiB).
pub const MAX_STORE_DELTA_PAYLOAD_BYTES: u64 = 67_108_864;

/// Borrowed base and target store artifact payloads for delta planning.
#[derive(Debug, Clone, Copy)]
pub struct StoreDeltaTransferRequest<'a> {
    /// Artifact payload already present in the receiver's local store.
    pub base_payload: &'a [u8],
    /// Target artifact payload held by the sender peer.
    pub target_payload: &'a [u8],
}

/// Request to plan a verified FastCDC delta directly from two
/// [`TransferObjectStore`] capabilities.
pub struct StoreBlobDeltaPlanRequest<'a> {
    /// Store capability holding the base artifact blob.
    pub base_store: &'a TransferObjectStore<'a>,
    /// Expected BLAKE3 digest of the base blob.
    pub base_digest: B3Digest,
    /// Store capability holding the target artifact blob.
    pub target_store: &'a TransferObjectStore<'a>,
    /// Expected BLAKE3 digest of the target blob.
    pub target_digest: B3Digest,
}

/// Verified delta transfer envelope emitted by a sender peer and validated
/// fail-closed by the receiver store adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreDeltaTransferEnvelope {
    /// Content-defined chunk recipe, missing chunk payloads, and Merkle/root digests.
    pub delta: VerifiedChunkDelta,
    /// Whole-blob BLAKE3 digest of the base artifact required on the receiver.
    pub source_blake3: [u8; 32],
    /// Whole-blob BLAKE3 digest of the reconstructed target artifact.
    pub target_blake3: [u8; 32],
    /// Total chunk payload bytes transmitted across the wire.
    pub wire_bytes: u64,
    /// Total bytes satisfied by reusing local or duplicate chunks.
    pub reused_bytes: u64,
    /// Transfer bandwidth savings in basis points (`0..=10_000`).
    pub savings_bps: u16,
}

/// Structured telemetry returned alongside a verified reconstructed store payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreDeltaTransferTelemetry {
    /// Whole-blob BLAKE3 digest of the receiver's verified local base artifact.
    pub source_blake3: [u8; 32],
    /// Whole-blob BLAKE3 digest of the verified reconstructed target artifact.
    pub target_blake3: [u8; 32],
    /// Binary BLAKE3 Merkle root over the ordered chunk recipe.
    pub chunk_merkle_root: [u8; 32],
    /// Total byte length of the reconstructed target artifact.
    pub total_bytes: u64,
    /// Total chunk payload bytes transmitted across the wire.
    pub wire_bytes: u64,
    /// Total bytes satisfied by reusing chunks without re-transmission.
    pub reused_bytes: u64,
    /// Number of recipe chunks reused without re-transmission.
    pub reused_chunks: u64,
    /// Number of chunks transmitted across the wire.
    pub transferred_chunks: u64,
    /// Transfer bandwidth savings in basis points (`0..=10_000`).
    pub savings_bps: u16,
}

/// Verified output returned by [`apply_store_delta_transfer`] and
/// [`FastCdcStoreTransfer::apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreDeltaTransferResult {
    /// Cryptographically verified reconstructed target artifact bytes.
    pub payload: Vec<u8>,
    /// Transfer accounting and digest telemetry for observability.
    pub telemetry: StoreDeltaTransferTelemetry,
}

/// Fail-closed errors returned by [`FastCdcStoreTransfer`],
/// [`plan_store_delta_transfer`], and [`apply_store_delta_transfer`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreDeltaTransferError {
    #[error("invalid FastCDC config: {0}")]
    InvalidConfig(#[from] FastCdcConfigError),
    #[error("max payload byte bound must be greater than zero, got {max_payload_bytes}")]
    InvalidMaxPayloadBytes { max_payload_bytes: u64 },
    #[error("store delta payload exceeds configured bound: {actual_bytes} > {max_payload_bytes} bytes")]
    PayloadTooLarge { actual_bytes: u64, max_payload_bytes: u64 },
    #[error("local base artifact payload failed BLAKE3 verification before delta apply")]
    BaseDigestMismatch { expected: [u8; 32], actual: [u8; 32] },
    #[error("store delta transfer envelope metadata mismatch in field '{field}'")]
    EnvelopeMetadataMismatch { field: &'static str },
    #[error("chunk delta verification failed: {0}")]
    DeltaVerification(#[from] DeltaVerifyError),
    #[error("store blob missing for requested BLAKE3 digest")]
    MissingStoreBlob { digest: [u8; 32] },
    #[error("store blob digest mismatch for requested BLAKE3 digest")]
    StoreBlobDigestMismatch { expected: [u8; 32], actual: [u8; 32] },
    #[error("store transfer I/O failed: {0}")]
    StoreIo(String),
}

/// Store-layer FastCDC verified chunk delta transfer engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastCdcStoreTransfer {
    chunker: FastCdcChunker,
    max_payload_bytes: u64,
}

impl Default for FastCdcStoreTransfer {
    fn default() -> Self {
        Self::default_16k()
    }
}

impl FastCdcStoreTransfer {
    /// Construct a validated [`FastCdcStoreTransfer`] adapter fail-closed.
    pub fn new(config: FastCdcConfig) -> Result<Self, FastCdcConfigError> {
        let chunker = FastCdcChunker::new(config)?;
        debug_assert_eq!(chunker.config(), config);
        Ok(Self {
            chunker,
            max_payload_bytes: MAX_STORE_DELTA_PAYLOAD_BYTES,
        })
    }

    /// Construct a store transfer adapter with the default 16 KiB FastCDC preset.
    pub const fn default_16k() -> Self {
        Self {
            chunker: FastCdcChunker::default_16k(),
            max_payload_bytes: MAX_STORE_DELTA_PAYLOAD_BYTES,
        }
    }

    /// Construct a store transfer adapter with the 4 KiB FastCDC preset.
    pub const fn small_4k() -> Self {
        Self {
            chunker: FastCdcChunker::small_4k(),
            max_payload_bytes: MAX_STORE_DELTA_PAYLOAD_BYTES,
        }
    }

    /// Override the maximum single-payload byte bound fail-closed.
    pub fn with_max_payload_bytes(mut self, max_payload_bytes: u64) -> Result<Self, StoreDeltaTransferError> {
        if max_payload_bytes == 0 {
            return Err(StoreDeltaTransferError::InvalidMaxPayloadBytes { max_payload_bytes });
        }
        self.max_payload_bytes = max_payload_bytes;
        debug_assert!(self.max_payload_bytes > 0);
        Ok(self)
    }

    /// Return the validated [`FastCdcConfig`] used by this transfer adapter.
    pub const fn config(&self) -> FastCdcConfig {
        self.chunker.config()
    }

    /// Return the configured maximum payload byte bound.
    pub const fn max_payload_bytes(&self) -> u64 {
        self.max_payload_bytes
    }

    /// Compute a verified [`StoreDeltaTransferEnvelope`] from a base artifact
    /// payload and a sender's target artifact payload.
    pub fn plan(
        &self,
        request: StoreDeltaTransferRequest<'_>,
    ) -> Result<StoreDeltaTransferEnvelope, StoreDeltaTransferError> {
        ensure_payload_within_bound(request.base_payload.len(), self.max_payload_bytes)?;
        ensure_payload_within_bound(request.target_payload.len(), self.max_payload_bytes)?;

        let source_blake3 = *blake3::hash(request.base_payload).as_bytes();
        let delta = chunk_and_diff_bytes(request.base_payload, request.target_payload, self.chunker.config())?;
        let target_blake3 = delta.expected_root_digest;
        let wire_bytes = delta.stats.transferred_bytes;
        let reused_bytes = delta.stats.reused_bytes;
        let savings_bps = delta.stats.savings_bps;

        debug_assert_eq!(target_blake3, *blake3::hash(request.target_payload).as_bytes());
        debug_assert_eq!(delta.stats.total_bytes(), usize_len_to_u64(request.target_payload.len()));

        Ok(StoreDeltaTransferEnvelope {
            delta,
            source_blake3,
            target_blake3,
            wire_bytes,
            reused_bytes,
            savings_bps,
        })
    }

    /// Verify a receiver's local base payload and `envelope`, reconstruct the
    /// target artifact fail-closed, and return the verified bytes + telemetry.
    pub fn apply(
        &self,
        local_base_payload: &[u8],
        envelope: &StoreDeltaTransferEnvelope,
    ) -> Result<StoreDeltaTransferResult, StoreDeltaTransferError> {
        ensure_payload_within_bound(local_base_payload.len(), self.max_payload_bytes)?;
        ensure_payload_within_bound(envelope.delta.expected_total_bytes, self.max_payload_bytes)?;

        apply_verified_envelope(local_base_payload, envelope)
    }

    /// Plan a verified FastCDC delta directly from blobs stored in
    /// [`TransferObjectStore`] capabilities.
    pub async fn plan_from_transfer_stores(
        &self,
        request: StoreBlobDeltaPlanRequest<'_>,
    ) -> Result<StoreDeltaTransferEnvelope, StoreDeltaTransferError> {
        let base_payload =
            read_verified_store_blob(request.base_store, &request.base_digest, self.max_payload_bytes).await?;
        let target_payload =
            read_verified_store_blob(request.target_store, &request.target_digest, self.max_payload_bytes).await?;
        self.plan(StoreDeltaTransferRequest {
            base_payload: &base_payload,
            target_payload: &target_payload,
        })
    }

    /// Apply a verified [`StoreDeltaTransferEnvelope`] against a base blob held
    /// in the receiver's local [`TransferObjectStore`].
    pub async fn apply_from_transfer_store(
        &self,
        local_store: &TransferObjectStore<'_>,
        envelope: &StoreDeltaTransferEnvelope,
    ) -> Result<StoreDeltaTransferResult, StoreDeltaTransferError> {
        let base_digest = B3Digest::from(&envelope.source_blake3);
        let base_payload = read_verified_store_blob(local_store, &base_digest, self.max_payload_bytes).await?;
        self.apply(&base_payload, envelope)
    }
}

/// Plan a verified store-layer FastCDC delta transfer using `config`.
pub fn plan_store_delta_transfer(
    request: StoreDeltaTransferRequest<'_>,
    config: FastCdcConfig,
) -> Result<StoreDeltaTransferEnvelope, StoreDeltaTransferError> {
    let transfer = FastCdcStoreTransfer::new(config)?;
    transfer.plan(request)
}

/// Apply and verify a [`StoreDeltaTransferEnvelope`] against a receiver's local
/// base payload fail-closed.
pub fn apply_store_delta_transfer(
    local_base_payload: &[u8],
    envelope: &StoreDeltaTransferEnvelope,
) -> Result<StoreDeltaTransferResult, StoreDeltaTransferError> {
    ensure_payload_within_bound(local_base_payload.len(), MAX_STORE_DELTA_PAYLOAD_BYTES)?;
    ensure_payload_within_bound(envelope.delta.expected_total_bytes, MAX_STORE_DELTA_PAYLOAD_BYTES)?;
    apply_verified_envelope(local_base_payload, envelope)
}

fn apply_verified_envelope(
    local_base_payload: &[u8],
    envelope: &StoreDeltaTransferEnvelope,
) -> Result<StoreDeltaTransferResult, StoreDeltaTransferError> {
    validate_envelope_invariants(envelope)?;

    let actual_base_blake3 = *blake3::hash(local_base_payload).as_bytes();
    if actual_base_blake3 != envelope.source_blake3 {
        return Err(StoreDeltaTransferError::BaseDigestMismatch {
            expected: envelope.source_blake3,
            actual: actual_base_blake3,
        });
    }
    debug_assert_eq!(actual_base_blake3, envelope.source_blake3);

    let payload = reconstruct_and_verify(local_base_payload, &envelope.delta)?;
    let actual_target_blake3 = *blake3::hash(&payload).as_bytes();
    if actual_target_blake3 != envelope.target_blake3 {
        return Err(StoreDeltaTransferError::DeltaVerification(DeltaVerifyError::RootDigestMismatch {
            expected: envelope.target_blake3,
            actual: actual_target_blake3,
        }));
    }
    debug_assert_eq!(actual_target_blake3, envelope.target_blake3);

    let telemetry = StoreDeltaTransferTelemetry {
        source_blake3: envelope.source_blake3,
        target_blake3: envelope.target_blake3,
        chunk_merkle_root: envelope.delta.chunk_merkle_root,
        total_bytes: usize_len_to_u64(payload.len()),
        wire_bytes: envelope.wire_bytes,
        reused_bytes: envelope.reused_bytes,
        reused_chunks: envelope.delta.stats.reused_chunks,
        transferred_chunks: envelope.delta.stats.transferred_chunks,
        savings_bps: envelope.savings_bps,
    };

    debug_assert_eq!(telemetry.wire_bytes.saturating_add(telemetry.reused_bytes), telemetry.total_bytes);

    Ok(StoreDeltaTransferResult { payload, telemetry })
}

fn validate_envelope_invariants(envelope: &StoreDeltaTransferEnvelope) -> Result<(), StoreDeltaTransferError> {
    if envelope.target_blake3 != envelope.delta.expected_root_digest {
        return Err(StoreDeltaTransferError::EnvelopeMetadataMismatch { field: "target_blake3" });
    }
    if envelope.wire_bytes != envelope.delta.stats.transferred_bytes {
        return Err(StoreDeltaTransferError::EnvelopeMetadataMismatch { field: "wire_bytes" });
    }
    if envelope.reused_bytes != envelope.delta.stats.reused_bytes {
        return Err(StoreDeltaTransferError::EnvelopeMetadataMismatch { field: "reused_bytes" });
    }
    if envelope.savings_bps != envelope.delta.stats.savings_bps {
        return Err(StoreDeltaTransferError::EnvelopeMetadataMismatch { field: "savings_bps" });
    }
    let observed_wire_bytes = envelope
        .delta
        .transmitted_chunks
        .iter()
        .fold(0u64, |acc, chunk| acc.saturating_add(usize_len_to_u64(chunk.bytes.len())));
    if observed_wire_bytes != envelope.wire_bytes {
        return Err(StoreDeltaTransferError::EnvelopeMetadataMismatch {
            field: "transmitted_chunks",
        });
    }
    debug_assert_eq!(envelope.target_blake3, envelope.delta.expected_root_digest);
    Ok(())
}

async fn read_verified_store_blob(
    store: &TransferObjectStore<'_>,
    digest: &B3Digest,
    max_payload_bytes: u64,
) -> Result<Vec<u8>, StoreDeltaTransferError> {
    let expected_digest = digest_to_array(digest);
    let maybe_reader =
        store.open_blob(digest).await.map_err(|err| StoreDeltaTransferError::StoreIo(err.to_string()))?;
    let Some(reader) = maybe_reader else {
        return Err(StoreDeltaTransferError::MissingStoreBlob {
            digest: expected_digest,
        });
    };

    let read_limit_bytes = max_payload_bytes.saturating_add(1);
    let mut bounded_reader = reader.take(read_limit_bytes);
    let mut bytes = Vec::new();
    let _read_count = bounded_reader
        .read_to_end(&mut bytes)
        .await
        .map_err(|err| StoreDeltaTransferError::StoreIo(err.to_string()))?;
    ensure_payload_within_bound(bytes.len(), max_payload_bytes)?;

    let actual_digest = *blake3::hash(&bytes).as_bytes();
    if actual_digest != expected_digest {
        return Err(StoreDeltaTransferError::StoreBlobDigestMismatch {
            expected: expected_digest,
            actual: actual_digest,
        });
    }
    debug_assert_eq!(actual_digest, expected_digest);
    Ok(bytes)
}

fn ensure_payload_within_bound(len_bytes: usize, max_payload_bytes: u64) -> Result<(), StoreDeltaTransferError> {
    let actual_bytes = usize_len_to_u64(len_bytes);
    if actual_bytes > max_payload_bytes {
        return Err(StoreDeltaTransferError::PayloadTooLarge {
            actual_bytes,
            max_payload_bytes,
        });
    }
    debug_assert!(actual_bytes <= max_payload_bytes);
    Ok(())
}

fn digest_to_array(digest: &B3Digest) -> [u8; 32] {
    let slice: &[u8] = digest.as_slice();
    let mut out = [0u8; 32];
    debug_assert_eq!(slice.len(), out.len());
    out.copy_from_slice(slice);
    out
}

fn usize_len_to_u64(len_bytes: usize) -> u64 {
    match u64::try_from(len_bytes) {
        Ok(value) => value,
        Err(_) => {
            assert!(std::mem::size_of::<usize>() <= std::mem::size_of::<u64>());
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_MIB: usize = 2 * 1024 * 1024;

    fn deterministic_store_payload(len_bytes: usize, seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len_bytes);
        let mut state = seed;
        for _ in 0..len_bytes {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            out.push((state >> 56) as u8);
        }
        out
    }

    #[test]
    fn store_delta_2mib_single_byte_edit_transfers_under_5_percent_and_reconstructs_identically() {
        let base_payload = deterministic_store_payload(TWO_MIB, 0x2801_1000_0000_0001);
        let mut target_payload = base_payload.clone();
        target_payload[TWO_MIB / 2] ^= 0x01;

        let envelope = plan_store_delta_transfer(
            StoreDeltaTransferRequest {
                base_payload: &base_payload,
                target_payload: &target_payload,
            },
            FastCdcConfig::DEFAULT_16K,
        )
        .expect("2 MiB single-byte edit must plan cleanly");

        assert_eq!(envelope.source_blake3, *blake3::hash(&base_payload).as_bytes());
        assert_eq!(envelope.target_blake3, *blake3::hash(&target_payload).as_bytes());
        assert!(
            envelope.wire_bytes * 20 < TWO_MIB as u64,
            "expected < 5% wire transfer on 2 MiB 1-byte edit, got {} / {} bytes ({} bps saved)",
            envelope.wire_bytes,
            TWO_MIB,
            envelope.savings_bps,
        );
        assert!(envelope.savings_bps >= 9_500);
        assert_eq!(envelope.wire_bytes + envelope.reused_bytes, TWO_MIB as u64);

        let applied = apply_store_delta_transfer(&base_payload, &envelope)
            .expect("receiver store must verify and reconstruct target payload");
        assert_eq!(applied.payload, target_payload);
        assert_eq!(applied.telemetry.source_blake3, envelope.source_blake3);
        assert_eq!(applied.telemetry.target_blake3, envelope.target_blake3);
        assert_eq!(applied.telemetry.chunk_merkle_root, envelope.delta.chunk_merkle_root);
        assert_eq!(applied.telemetry.total_bytes, TWO_MIB as u64);
        assert_eq!(applied.telemetry.wire_bytes, envelope.wire_bytes);
        assert_eq!(applied.telemetry.reused_bytes, envelope.reused_bytes);
        assert_eq!(applied.telemetry.savings_bps, envelope.savings_bps);
    }

    #[test]
    fn store_delta_2mib_17_byte_shift_transfers_under_5_percent_and_reconstructs_identically() {
        let base_payload = deterministic_store_payload(TWO_MIB, 0x2802_2000_0000_0002);
        let insert_offset = 193usize;
        let shift_bytes: [u8; 17] = *b"store-fastcdc-17!";

        let mut target_payload = Vec::with_capacity(base_payload.len() + shift_bytes.len());
        target_payload.extend_from_slice(&base_payload[..insert_offset]);
        target_payload.extend_from_slice(&shift_bytes);
        target_payload.extend_from_slice(&base_payload[insert_offset..]);

        let adapter = FastCdcStoreTransfer::default_16k();
        let envelope = adapter
            .plan(StoreDeltaTransferRequest {
                base_payload: &base_payload,
                target_payload: &target_payload,
            })
            .expect("2 MiB +17B shift must plan cleanly");

        assert!(
            envelope.wire_bytes * 20 < target_payload.len() as u64,
            "expected < 5% wire transfer on 2 MiB +17B shift, got {} / {} bytes ({} bps saved)",
            envelope.wire_bytes,
            target_payload.len(),
            envelope.savings_bps,
        );
        assert!(envelope.savings_bps >= 9_500);

        let applied = adapter
            .apply(&base_payload, &envelope)
            .expect("receiver store must reconstruct shifted payload identically");
        assert_eq!(applied.payload, target_payload);
        assert_eq!(applied.telemetry.total_bytes, target_payload.len() as u64);
        assert_eq!(applied.telemetry.wire_bytes, envelope.wire_bytes);
        assert_eq!(applied.telemetry.savings_bps, envelope.savings_bps);
    }

    #[test]
    fn store_delta_fails_closed_on_wrong_base_digest_chunk_corruption_and_envelope_tamper() {
        let base_payload = deterministic_store_payload(256 * 1024, 0x2803_3000_0000_0003);
        let mut target_payload = base_payload.clone();
        target_payload[128 * 1024] ^= 0x55;

        let envelope = plan_store_delta_transfer(
            StoreDeltaTransferRequest {
                base_payload: &base_payload,
                target_payload: &target_payload,
            },
            FastCdcConfig::SMALL_4K,
        )
        .expect("delta planning must succeed");

        // 1. Wrong local base payload (1-bit mutation) fails closed before chunk reconstruction.
        let mut wrong_base = base_payload.clone();
        wrong_base[0] ^= 0x01;
        let wrong_base_err =
            apply_store_delta_transfer(&wrong_base, &envelope).expect_err("wrong base digest must fail closed");
        assert!(matches!(
            wrong_base_err,
            StoreDeltaTransferError::BaseDigestMismatch { expected, actual }
                if expected == envelope.source_blake3 && actual == *blake3::hash(&wrong_base).as_bytes()
        ));

        // 2. 1-bit corruption in a transmitted chunk fails closed with ChunkDigestMismatch.
        let mut corrupted_chunk = envelope.clone();
        corrupted_chunk.delta.transmitted_chunks[0].bytes[0] ^= 0x80;
        let chunk_err = apply_store_delta_transfer(&base_payload, &corrupted_chunk)
            .expect_err("1-bit chunk corruption must fail closed");
        assert!(matches!(
            chunk_err,
            StoreDeltaTransferError::DeltaVerification(DeltaVerifyError::ChunkDigestMismatch { index: 0, .. })
        ));

        // 3. Tampered Merkle root fails closed.
        let mut bad_merkle = envelope.clone();
        bad_merkle.delta.chunk_merkle_root[0] ^= 0x01;
        let merkle_err =
            apply_store_delta_transfer(&base_payload, &bad_merkle).expect_err("bad merkle root must fail closed");
        assert!(matches!(
            merkle_err,
            StoreDeltaTransferError::DeltaVerification(DeltaVerifyError::ChunkMerkleRootMismatch { .. })
        ));

        // 4. Tampered envelope metadata fields fail closed.
        let mut bad_target = envelope.clone();
        bad_target.target_blake3[0] ^= 0x01;
        assert_eq!(
            apply_store_delta_transfer(&base_payload, &bad_target),
            Err(StoreDeltaTransferError::EnvelopeMetadataMismatch { field: "target_blake3" })
        );

        let mut bad_wire = envelope.clone();
        bad_wire.wire_bytes = bad_wire.wire_bytes.saturating_add(1);
        assert_eq!(
            apply_store_delta_transfer(&base_payload, &bad_wire),
            Err(StoreDeltaTransferError::EnvelopeMetadataMismatch { field: "wire_bytes" })
        );

        let mut bad_savings = envelope;
        bad_savings.savings_bps = bad_savings.savings_bps.wrapping_sub(1);
        assert_eq!(
            apply_store_delta_transfer(&base_payload, &bad_savings),
            Err(StoreDeltaTransferError::EnvelopeMetadataMismatch { field: "savings_bps" })
        );
    }

    #[test]
    fn store_delta_identical_empty_and_bound_enforcement() {
        let payload = deterministic_store_payload(64 * 1024, 0x2804_4000_0000_0004);
        let identical = plan_store_delta_transfer(
            StoreDeltaTransferRequest {
                base_payload: &payload,
                target_payload: &payload,
            },
            FastCdcConfig::SMALL_4K,
        )
        .expect("identical transfer must succeed");
        assert_eq!(identical.wire_bytes, 0);
        assert_eq!(identical.savings_bps, 10_000);
        let applied = apply_store_delta_transfer(&payload, &identical).expect("identical apply must succeed");
        assert_eq!(applied.payload, payload);

        let bounded = FastCdcStoreTransfer::small_4k()
            .with_max_payload_bytes(1024)
            .expect("positive bound must be accepted");
        assert_eq!(
            FastCdcStoreTransfer::small_4k().with_max_payload_bytes(0),
            Err(StoreDeltaTransferError::InvalidMaxPayloadBytes { max_payload_bytes: 0 })
        );
        assert_eq!(
            bounded.plan(StoreDeltaTransferRequest {
                base_payload: &payload,
                target_payload: &payload,
            }),
            Err(StoreDeltaTransferError::PayloadTooLarge {
                actual_bytes: 65_536,
                max_payload_bytes: 1024,
            })
        );
    }

    #[test]
    fn store_delta_envelope_serde_json_roundtrip_and_unknown_field_rejection() {
        let base_payload = deterministic_store_payload(256 * 1024, 0x2805_5000_0000_0005);
        let mut target_payload = base_payload.clone();
        target_payload[100_000] ^= 0x42;

        let envelope = FastCdcStoreTransfer::default_16k()
            .plan(StoreDeltaTransferRequest {
                base_payload: &base_payload,
                target_payload: &target_payload,
            })
            .expect("delta planning must succeed");

        let encoded = serde_json::to_vec(&envelope).expect("envelope must serialize cleanly");
        let decoded: StoreDeltaTransferEnvelope =
            serde_json::from_slice(&encoded).expect("envelope must deserialize cleanly");
        assert_eq!(decoded, envelope);

        let applied = FastCdcStoreTransfer::default_16k()
            .apply(&base_payload, &decoded)
            .expect("decoded envelope must apply");
        assert_eq!(applied.payload, target_payload);

        let mut tampered_value: serde_json::Value =
            serde_json::from_slice(&encoded).expect("envelope JSON must parse as Value");
        tampered_value
            .as_object_mut()
            .expect("envelope JSON must be an object")
            .insert("unexpected_field".to_string(), serde_json::Value::Bool(true));
        let tampered_bytes = serde_json::to_vec(&tampered_value).expect("re-encoding tampered JSON must succeed");
        let err = serde_json::from_slice::<StoreDeltaTransferEnvelope>(&tampered_bytes)
            .expect_err("unknown fields must fail closed");
        assert!(err.to_string().contains("unknown field"), "unexpected error: {err}");
    }
}
