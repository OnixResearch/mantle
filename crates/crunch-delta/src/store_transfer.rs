#![forbid(unsafe_code)]

//! Store-layer FastCDC verified chunk delta transfer adapter.
//!
//! Bridges `crunch_delta::fastcdc` content-defined chunking and fail-closed
//! BLAKE3/Merkle reconstruction with `crunch_store` artifact payloads and
//! [`crunch_store::TransferObjectStore`] blob readers.

use crunch_delta_core::ChunkDeltaStats;
use crunch_delta_core::FastCdcConfig;
use crunch_delta_core::FastCdcConfigError;
use crunch_store::TransferObjectStore;
use serde::Deserialize;
use serde::Serialize;
use snix_castore::B3Digest;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;

use crate::fastcdc::ChunkRecipeEntry;
use crate::fastcdc::DeltaVerifyError;
use crate::fastcdc::FastCdcChunker;
use crate::fastcdc::TransmittedChunk;
use crate::fastcdc::VerifiedChunkDelta;
use crate::fastcdc::chunk_and_diff_bytes;
use crate::fastcdc::reconstruct_and_verify;

/// Default upper bound for a single store artifact payload transferred via
/// [`FastCdcStoreTransfer`] (64 MiB).
pub const MAX_STORE_DELTA_PAYLOAD_BYTES: u64 = 67_108_864;

/// Default minimum bandwidth savings required to stream a FastCDC delta rather
/// than falling back to a full blob (`1_000` bps == 10.00% savings).
pub const DEFAULT_PEER_DELTA_MIN_SAVINGS_BPS: u16 = 1_000;

/// Maximum basis-point value (`10_000` bps == 100.00%).
pub const MAX_PEER_DELTA_SAVINGS_BPS: u16 = 10_000;

/// Fixed byte length of a binary-framed [`PeerDeltaPullRequest`].
pub const PEER_DELTA_REQUEST_WIRE_BYTES: usize = 79;

const PEER_DELTA_REQUEST_MAGIC: [u8; 4] = *b"MPR1";
const PEER_DELTA_FRAME_MAGIC: [u8; 4] = *b"MPD1";
const PEER_DELTA_FRAME_HEADER_BYTES: usize = 13;
const PEER_DELTA_FRAME_TAG_IDENTICAL: u8 = 0;
const PEER_DELTA_FRAME_TAG_VERIFIED_DELTA: u8 = 1;
const PEER_DELTA_FRAME_TAG_FULL_BLOB: u8 = 2;
const PEER_DELTA_FALLBACK_TAG_NO_LOCAL_BASE: u8 = 0;
const PEER_DELTA_FALLBACK_TAG_BASE_UNAVAILABLE: u8 = 1;
const PEER_DELTA_FALLBACK_TAG_BELOW_SAVINGS_THRESHOLD: u8 = 2;
const MAX_PEER_DELTA_RECIPE_ENTRIES: usize = 1_048_576;
const PEER_DELTA_FRAME_OVERHEAD_BYTES: u64 = 16 * 1024 * 1024;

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
/// [`FastCdcPeerDeltaNegotiator`], [`plan_store_delta_transfer`], and
/// [`apply_store_delta_transfer`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreDeltaTransferError {
    #[error("invalid FastCDC config: {0}")]
    InvalidConfig(#[from] FastCdcConfigError),
    #[error("max payload byte bound must be greater than zero, got {max_payload_bytes}")]
    InvalidMaxPayloadBytes { max_payload_bytes: u64 },
    #[error("min savings threshold must be <= {MAX_PEER_DELTA_SAVINGS_BPS} bps, got {min_savings_bps}")]
    InvalidMinSavingsBps { min_savings_bps: u16 },
    #[error("store delta payload exceeds configured bound: {actual_bytes} > {max_payload_bytes} bytes")]
    PayloadTooLarge { actual_bytes: u64, max_payload_bytes: u64 },
    #[error("peer delta wire frame exceeds configured bound: {actual_bytes} > {max_frame_bytes} bytes")]
    WireFrameTooLarge { actual_bytes: u64, max_frame_bytes: u64 },
    #[error("local base artifact payload failed BLAKE3 verification before delta apply")]
    BaseDigestMismatch { expected: [u8; 32], actual: [u8; 32] },
    #[error("received target artifact payload failed BLAKE3 verification")]
    TargetDigestMismatch { expected: [u8; 32], actual: [u8; 32] },
    #[error("store delta transfer envelope metadata mismatch in field '{field}'")]
    EnvelopeMetadataMismatch { field: &'static str },
    #[error("peer delta protocol violation: {detail}")]
    PeerProtocolViolation { detail: &'static str },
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

/// Receiver-initiated FastCDC verified delta pull negotiation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerDeltaPullRequest {
    /// Expected whole-blob BLAKE3 digest of the target artifact.
    pub target_digest: [u8; 32],
    /// Optional whole-blob BLAKE3 digest of a local base artifact on the receiver.
    pub base_digest: Option<[u8; 32]>,
    /// Maximum accepted payload size in bytes.
    pub max_payload_bytes: u64,
    /// Minimum bandwidth savings in basis points (`0..=10_000`) required to stream a delta.
    pub min_savings_bps: u16,
}

impl PeerDeltaPullRequest {
    /// Create a peer delta pull request with default payload ceiling (64 MiB)
    /// and default savings threshold (`1_000` bps == 10%).
    pub const fn new(target_digest: [u8; 32], base_digest: Option<[u8; 32]>) -> Self {
        Self {
            target_digest,
            base_digest,
            max_payload_bytes: MAX_STORE_DELTA_PAYLOAD_BYTES,
            min_savings_bps: DEFAULT_PEER_DELTA_MIN_SAVINGS_BPS,
        }
    }

    /// Override the maximum payload byte ceiling for this request.
    pub const fn with_max_payload_bytes(mut self, max_payload_bytes: u64) -> Self {
        self.max_payload_bytes = max_payload_bytes;
        self
    }

    /// Override the minimum required savings threshold in basis points (`0..=10_000`).
    pub const fn with_min_savings_bps(mut self, min_savings_bps: u16) -> Self {
        self.min_savings_bps = min_savings_bps;
        self
    }

    /// Validate request bounds fail-closed.
    pub fn validate(&self) -> Result<(), StoreDeltaTransferError> {
        if self.max_payload_bytes == 0 {
            return Err(StoreDeltaTransferError::InvalidMaxPayloadBytes {
                max_payload_bytes: self.max_payload_bytes,
            });
        }
        if self.min_savings_bps > MAX_PEER_DELTA_SAVINGS_BPS {
            return Err(StoreDeltaTransferError::InvalidMinSavingsBps {
                min_savings_bps: self.min_savings_bps,
            });
        }
        debug_assert!(self.max_payload_bytes > 0);
        debug_assert!(self.min_savings_bps <= MAX_PEER_DELTA_SAVINGS_BPS);
        Ok(())
    }
}

/// Reason why a sender peer fell back from FastCDC verified delta to a full blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerDeltaFallbackReason {
    /// Receiver did not advertise a local base artifact digest.
    NoLocalBase,
    /// Sender does not possess the advertised base blob (or base exceeds payload bound).
    BaseUnavailable,
    /// FastCDC delta savings fell below `request.min_savings_bps`.
    BelowSavingsThreshold,
}

/// Transfer mode executed for a negotiated peer pull.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerDeltaTransferMode {
    /// Local base already matched `target_digest` with zero payload bytes transmitted.
    Identical,
    /// FastCDC verified chunk delta envelope streamed and reconstructed fail-closed.
    VerifiedDelta,
    /// Full target blob streamed and verified fail-closed by whole-blob BLAKE3.
    FullBlob,
}

/// Wire frame emitted by a sender peer in response to [`PeerDeltaPullRequest`].
// Wire protocol enum deliberately keeps the delta envelope unboxed so callers can
// match frames directly without indirection.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PeerDeltaWireFrame {
    /// Fast-path: receiver's advertised `base_digest` matches `target_digest`.
    Identical,
    /// FastCDC verified chunk delta envelope achieving at least `min_savings_bps`.
    VerifiedDelta(StoreDeltaTransferEnvelope),
    /// Clean fallback to a full BLAKE3-verified target blob.
    FullBlob {
        target_blake3: [u8; 32],
        fallback_reason: PeerDeltaFallbackReason,
        payload: Vec<u8>,
    },
}

/// Structured telemetry returned after fail-closed verification of a peer pull.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerDeltaPullTelemetry {
    /// Transfer path selected and verified (`Identical`, `VerifiedDelta`, or `FullBlob`).
    pub mode: PeerDeltaTransferMode,
    /// Verified whole-blob BLAKE3 digest of the target artifact.
    pub target_blake3: [u8; 32],
    /// Optional local base BLAKE3 digest advertised by the receiver.
    pub base_blake3: Option<[u8; 32]>,
    /// Payload bytes transmitted across the wire (0 for `Identical`, chunk bytes for
    /// `VerifiedDelta`, full bytes for `FullBlob`).
    pub wire_bytes: u64,
    /// Total verified byte length of the reconstructed or received target artifact.
    pub target_bytes: u64,
    /// Observed bandwidth savings in basis points (`0..=10_000`).
    pub savings_bps: u16,
    /// Explicit fallback reason when `mode == PeerDeltaTransferMode::FullBlob`.
    pub fallback_reason: Option<PeerDeltaFallbackReason>,
}

/// Cryptographically verified output of [`FastCdcPeerDeltaNegotiator::receive_frame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerDeltaPullOutcome {
    /// Verified target artifact bytes matching `request.target_digest`.
    pub payload: Vec<u8>,
    /// Structured transfer mode, savings, and fallback telemetry.
    pub telemetry: PeerDeltaPullTelemetry,
}

/// Fail-closed peer FastCDC verified chunk delta pull negotiator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastCdcPeerDeltaNegotiator {
    transfer: FastCdcStoreTransfer,
}

impl Default for FastCdcPeerDeltaNegotiator {
    fn default() -> Self {
        Self::default_16k()
    }
}

impl FastCdcPeerDeltaNegotiator {
    /// Construct a validated peer delta negotiator from `config`.
    pub fn new(config: FastCdcConfig) -> Result<Self, FastCdcConfigError> {
        let transfer = FastCdcStoreTransfer::new(config)?;
        debug_assert_eq!(transfer.config(), config);
        debug_assert!(transfer.max_payload_bytes() > 0);
        Ok(Self { transfer })
    }

    /// Construct a peer delta negotiator using the 16 KiB FastCDC preset.
    pub const fn default_16k() -> Self {
        Self {
            transfer: FastCdcStoreTransfer::default_16k(),
        }
    }

    /// Construct a peer delta negotiator using the 4 KiB FastCDC preset.
    pub const fn small_4k() -> Self {
        Self {
            transfer: FastCdcStoreTransfer::small_4k(),
        }
    }

    /// Override the maximum single-payload byte bound fail-closed.
    pub fn with_max_payload_bytes(mut self, max_payload_bytes: u64) -> Result<Self, StoreDeltaTransferError> {
        self.transfer = self.transfer.with_max_payload_bytes(max_payload_bytes)?;
        debug_assert_eq!(self.transfer.max_payload_bytes(), max_payload_bytes);
        debug_assert!(self.transfer.max_payload_bytes() > 0);
        Ok(self)
    }

    /// Return the underlying [`FastCdcStoreTransfer`] configuration.
    pub const fn transfer(&self) -> FastCdcStoreTransfer {
        self.transfer
    }

    /// Negotiate and produce a sender [`PeerDeltaWireFrame`] from in-memory target
    /// and optional base blobs.
    pub fn serve_bytes(
        &self,
        request: &PeerDeltaPullRequest,
        target_payload: &[u8],
        base_payload: Option<&[u8]>,
    ) -> Result<PeerDeltaWireFrame, StoreDeltaTransferError> {
        request.validate()?;
        let effective_max_bytes = self.effective_max_payload_bytes(request);
        ensure_payload_within_bound(target_payload.len(), effective_max_bytes)?;

        let actual_target_blake3 = *blake3::hash(target_payload).as_bytes();
        if actual_target_blake3 != request.target_digest {
            return Err(StoreDeltaTransferError::StoreBlobDigestMismatch {
                expected: request.target_digest,
                actual: actual_target_blake3,
            });
        }
        debug_assert_eq!(actual_target_blake3, request.target_digest);

        let Some(expected_base_digest) = request.base_digest else {
            return Ok(full_blob_frame(request.target_digest, PeerDeltaFallbackReason::NoLocalBase, target_payload));
        };
        if expected_base_digest == request.target_digest {
            return Ok(PeerDeltaWireFrame::Identical);
        }
        let Some(base_bytes) = base_payload else {
            return Ok(full_blob_frame(
                request.target_digest,
                PeerDeltaFallbackReason::BaseUnavailable,
                target_payload,
            ));
        };
        if usize_len_to_u64(base_bytes.len()) > effective_max_bytes {
            return Ok(full_blob_frame(
                request.target_digest,
                PeerDeltaFallbackReason::BaseUnavailable,
                target_payload,
            ));
        }

        let actual_base_blake3 = *blake3::hash(base_bytes).as_bytes();
        if actual_base_blake3 != expected_base_digest {
            return Err(StoreDeltaTransferError::BaseDigestMismatch {
                expected: expected_base_digest,
                actual: actual_base_blake3,
            });
        }

        let bounded_transfer = self.transfer.with_max_payload_bytes(effective_max_bytes)?;
        let envelope = bounded_transfer.plan(StoreDeltaTransferRequest {
            base_payload: base_bytes,
            target_payload,
        })?;
        debug_assert_eq!(envelope.target_blake3, request.target_digest);

        if envelope.savings_bps >= request.min_savings_bps {
            return Ok(PeerDeltaWireFrame::VerifiedDelta(envelope));
        }
        Ok(full_blob_frame(
            request.target_digest,
            PeerDeltaFallbackReason::BelowSavingsThreshold,
            target_payload,
        ))
    }

    /// Negotiate and produce a sender [`PeerDeltaWireFrame`] directly from a
    /// [`TransferObjectStore`] capability.
    pub async fn serve_from_transfer_store(
        &self,
        sender_store: &TransferObjectStore<'_>,
        request: &PeerDeltaPullRequest,
    ) -> Result<PeerDeltaWireFrame, StoreDeltaTransferError> {
        request.validate()?;
        let effective_max_bytes = self.effective_max_payload_bytes(request);
        let target_digest = B3Digest::from(&request.target_digest);
        let target_payload = read_verified_store_blob(sender_store, &target_digest, effective_max_bytes).await?;
        debug_assert_eq!(*blake3::hash(&target_payload).as_bytes(), request.target_digest);

        if request.base_digest == Some(request.target_digest) {
            return Ok(PeerDeltaWireFrame::Identical);
        }

        let base_payload = match request.base_digest {
            None => None,
            Some(base_raw) => {
                let base_digest = B3Digest::from(&base_raw);
                match read_verified_store_blob(sender_store, &base_digest, effective_max_bytes).await {
                    Ok(bytes) => Some(bytes),
                    Err(
                        StoreDeltaTransferError::MissingStoreBlob { .. }
                        | StoreDeltaTransferError::PayloadTooLarge { .. },
                    ) => None,
                    Err(other) => return Err(other),
                }
            }
        };

        let frame = self.serve_bytes(request, &target_payload, base_payload.as_deref())?;
        debug_assert!(effective_max_bytes > 0);
        Ok(frame)
    }

    /// Verify a received [`PeerDeltaWireFrame`] fail-closed across all transfer paths
    /// (`Identical`, `VerifiedDelta`, `FullBlob`), guaranteeing exact `target_digest`
    /// BLAKE3 match before returning any bytes.
    pub fn receive_frame(
        &self,
        request: &PeerDeltaPullRequest,
        local_base_payload: Option<&[u8]>,
        frame: &PeerDeltaWireFrame,
    ) -> Result<PeerDeltaPullOutcome, StoreDeltaTransferError> {
        request.validate()?;
        let effective_max_bytes = self.effective_max_payload_bytes(request);
        match frame {
            PeerDeltaWireFrame::Identical => {
                self.receive_identical_frame(request, local_base_payload, effective_max_bytes)
            }
            PeerDeltaWireFrame::VerifiedDelta(envelope) => {
                self.receive_delta_frame(request, local_base_payload, envelope, effective_max_bytes)
            }
            PeerDeltaWireFrame::FullBlob {
                target_blake3,
                fallback_reason,
                payload,
            } => receive_full_blob_frame(request, *target_blake3, *fallback_reason, payload, effective_max_bytes),
        }
    }

    /// Execute a receiver-side negotiated peer delta pull over an async byte stream,
    /// returning the verified outcome and total framed response bytes read from the wire.
    pub async fn pull_over_stream<S>(
        &self,
        stream: &mut S,
        request: &PeerDeltaPullRequest,
        local_base_payload: Option<&[u8]>,
    ) -> Result<(PeerDeltaPullOutcome, u64), StoreDeltaTransferError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        request.validate()?;
        let effective_max_bytes = self.effective_max_payload_bytes(request);
        let _request_bytes = write_peer_delta_request(stream, request).await?;
        let (frame, framed_wire_bytes) = read_peer_delta_frame(stream, effective_max_bytes).await?;
        let outcome = self.receive_frame(request, local_base_payload, &frame)?;
        debug_assert_eq!(*blake3::hash(&outcome.payload).as_bytes(), request.target_digest);
        debug_assert!(framed_wire_bytes >= usize_len_to_u64(PEER_DELTA_FRAME_HEADER_BYTES));
        Ok((outcome, framed_wire_bytes))
    }

    /// Serve one negotiated peer delta pull over an async byte stream backed by a
    /// [`TransferObjectStore`], returning total framed response bytes written.
    pub async fn serve_over_stream_from_store<S>(
        &self,
        stream: &mut S,
        sender_store: &TransferObjectStore<'_>,
    ) -> Result<u64, StoreDeltaTransferError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let request = read_peer_delta_request(stream).await?;
        let effective_max_bytes = self.effective_max_payload_bytes(&request);
        let frame = self.serve_from_transfer_store(sender_store, &request).await?;
        let framed_wire_bytes = write_peer_delta_frame(stream, &frame, effective_max_bytes).await?;
        debug_assert!(framed_wire_bytes >= usize_len_to_u64(PEER_DELTA_FRAME_HEADER_BYTES));
        Ok(framed_wire_bytes)
    }

    fn effective_max_payload_bytes(&self, request: &PeerDeltaPullRequest) -> u64 {
        let effective = request.max_payload_bytes.min(self.transfer.max_payload_bytes());
        debug_assert!(effective <= self.transfer.max_payload_bytes());
        debug_assert!(effective <= request.max_payload_bytes);
        effective
    }

    fn receive_identical_frame(
        &self,
        request: &PeerDeltaPullRequest,
        local_base_payload: Option<&[u8]>,
        effective_max_bytes: u64,
    ) -> Result<PeerDeltaPullOutcome, StoreDeltaTransferError> {
        if request.base_digest != Some(request.target_digest) {
            return Err(StoreDeltaTransferError::PeerProtocolViolation {
                detail: "sender replied Identical when base_digest != target_digest",
            });
        }
        let Some(base_bytes) = local_base_payload else {
            return Err(StoreDeltaTransferError::PeerProtocolViolation {
                detail: "sender replied Identical without local base payload",
            });
        };
        ensure_payload_within_bound(base_bytes.len(), effective_max_bytes)?;

        let actual_blake3 = *blake3::hash(base_bytes).as_bytes();
        if actual_blake3 != request.target_digest {
            return Err(StoreDeltaTransferError::BaseDigestMismatch {
                expected: request.target_digest,
                actual: actual_blake3,
            });
        }
        let target_bytes = usize_len_to_u64(base_bytes.len());
        debug_assert_eq!(actual_blake3, request.target_digest);
        debug_assert!(target_bytes <= effective_max_bytes);

        Ok(PeerDeltaPullOutcome {
            payload: base_bytes.to_vec(),
            telemetry: PeerDeltaPullTelemetry {
                mode: PeerDeltaTransferMode::Identical,
                target_blake3: request.target_digest,
                base_blake3: request.base_digest,
                wire_bytes: 0,
                target_bytes,
                savings_bps: MAX_PEER_DELTA_SAVINGS_BPS,
                fallback_reason: None,
            },
        })
    }

    fn receive_delta_frame(
        &self,
        request: &PeerDeltaPullRequest,
        local_base_payload: Option<&[u8]>,
        envelope: &StoreDeltaTransferEnvelope,
        effective_max_bytes: u64,
    ) -> Result<PeerDeltaPullOutcome, StoreDeltaTransferError> {
        let Some(expected_base_digest) = request.base_digest else {
            return Err(StoreDeltaTransferError::PeerProtocolViolation {
                detail: "sender replied VerifiedDelta when receiver offered no base_digest",
            });
        };
        let Some(base_bytes) = local_base_payload else {
            return Err(StoreDeltaTransferError::PeerProtocolViolation {
                detail: "sender replied VerifiedDelta without local base payload",
            });
        };
        if envelope.source_blake3 != expected_base_digest {
            return Err(StoreDeltaTransferError::BaseDigestMismatch {
                expected: expected_base_digest,
                actual: envelope.source_blake3,
            });
        }
        if envelope.target_blake3 != request.target_digest {
            return Err(StoreDeltaTransferError::TargetDigestMismatch {
                expected: request.target_digest,
                actual: envelope.target_blake3,
            });
        }

        let bounded_transfer = self.transfer.with_max_payload_bytes(effective_max_bytes)?;
        let applied = bounded_transfer.apply(base_bytes, envelope)?;
        let verified_target_blake3 = *blake3::hash(&applied.payload).as_bytes();
        if verified_target_blake3 != request.target_digest {
            return Err(StoreDeltaTransferError::TargetDigestMismatch {
                expected: request.target_digest,
                actual: verified_target_blake3,
            });
        }
        debug_assert_eq!(verified_target_blake3, request.target_digest);
        debug_assert_eq!(applied.telemetry.target_blake3, request.target_digest);

        Ok(PeerDeltaPullOutcome {
            payload: applied.payload,
            telemetry: PeerDeltaPullTelemetry {
                mode: PeerDeltaTransferMode::VerifiedDelta,
                target_blake3: applied.telemetry.target_blake3,
                base_blake3: Some(applied.telemetry.source_blake3),
                wire_bytes: applied.telemetry.wire_bytes,
                target_bytes: applied.telemetry.total_bytes,
                savings_bps: applied.telemetry.savings_bps,
                fallback_reason: None,
            },
        })
    }
}

fn full_blob_frame(
    target_blake3: [u8; 32],
    fallback_reason: PeerDeltaFallbackReason,
    target_payload: &[u8],
) -> PeerDeltaWireFrame {
    debug_assert_eq!(*blake3::hash(target_payload).as_bytes(), target_blake3);
    PeerDeltaWireFrame::FullBlob {
        target_blake3,
        fallback_reason,
        payload: target_payload.to_vec(),
    }
}

fn receive_full_blob_frame(
    request: &PeerDeltaPullRequest,
    target_blake3: [u8; 32],
    fallback_reason: PeerDeltaFallbackReason,
    payload: &[u8],
    effective_max_bytes: u64,
) -> Result<PeerDeltaPullOutcome, StoreDeltaTransferError> {
    if target_blake3 != request.target_digest {
        return Err(StoreDeltaTransferError::TargetDigestMismatch {
            expected: request.target_digest,
            actual: target_blake3,
        });
    }
    ensure_payload_within_bound(payload.len(), effective_max_bytes)?;

    let actual_target_blake3 = *blake3::hash(payload).as_bytes();
    if actual_target_blake3 != request.target_digest {
        return Err(StoreDeltaTransferError::TargetDigestMismatch {
            expected: request.target_digest,
            actual: actual_target_blake3,
        });
    }
    let target_bytes = usize_len_to_u64(payload.len());
    debug_assert_eq!(actual_target_blake3, request.target_digest);
    debug_assert!(target_bytes <= effective_max_bytes);

    Ok(PeerDeltaPullOutcome {
        payload: payload.to_vec(),
        telemetry: PeerDeltaPullTelemetry {
            mode: PeerDeltaTransferMode::FullBlob,
            target_blake3: request.target_digest,
            base_blake3: request.base_digest,
            wire_bytes: target_bytes,
            target_bytes,
            savings_bps: 0,
            fallback_reason: Some(fallback_reason),
        },
    })
}

/// Encode a [`PeerDeltaPullRequest`] into its fixed 79-byte wire representation.
pub fn encode_peer_delta_request_bytes(
    request: &PeerDeltaPullRequest,
) -> Result<[u8; PEER_DELTA_REQUEST_WIRE_BYTES], StoreDeltaTransferError> {
    request.validate()?;
    let mut buf = [0u8; PEER_DELTA_REQUEST_WIRE_BYTES];
    buf[0..4].copy_from_slice(&PEER_DELTA_REQUEST_MAGIC);
    buf[4..36].copy_from_slice(&request.target_digest);
    match request.base_digest {
        Some(base) => {
            buf[36] = 1;
            buf[37..69].copy_from_slice(&base);
        }
        None => {
            buf[36] = 0;
        }
    }
    buf[69..77].copy_from_slice(&request.max_payload_bytes.to_be_bytes());
    buf[77..79].copy_from_slice(&request.min_savings_bps.to_be_bytes());
    debug_assert_eq!(&buf[0..4], &PEER_DELTA_REQUEST_MAGIC);
    debug_assert_eq!(buf.len(), PEER_DELTA_REQUEST_WIRE_BYTES);
    Ok(buf)
}

/// Decode and validate a fixed 79-byte binary [`PeerDeltaPullRequest`].
pub fn decode_peer_delta_request_bytes(bytes: &[u8]) -> Result<PeerDeltaPullRequest, StoreDeltaTransferError> {
    if bytes.len() != PEER_DELTA_REQUEST_WIRE_BYTES {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "invalid peer delta request length",
        });
    }
    if bytes[0..4] != PEER_DELTA_REQUEST_MAGIC {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "invalid peer delta request magic",
        });
    }

    let mut target_digest = [0u8; 32];
    target_digest.copy_from_slice(&bytes[4..36]);

    let base_digest = match bytes[36] {
        0 => None,
        1 => {
            let mut digest = [0u8; 32];
            digest.copy_from_slice(&bytes[37..69]);
            Some(digest)
        }
        _ => {
            return Err(StoreDeltaTransferError::PeerProtocolViolation {
                detail: "invalid peer delta request base flag",
            });
        }
    };

    let mut max_bytes_raw = [0u8; 8];
    max_bytes_raw.copy_from_slice(&bytes[69..77]);
    let max_payload_bytes = u64::from_be_bytes(max_bytes_raw);

    let mut min_savings_raw = [0u8; 2];
    min_savings_raw.copy_from_slice(&bytes[77..79]);
    let min_savings_bps = u16::from_be_bytes(min_savings_raw);

    let request = PeerDeltaPullRequest {
        target_digest,
        base_digest,
        max_payload_bytes,
        min_savings_bps,
    };
    request.validate()?;
    debug_assert_eq!(bytes.len(), PEER_DELTA_REQUEST_WIRE_BYTES);
    Ok(request)
}

/// Encode a [`PeerDeltaWireFrame`] into a compact, length-prefixed binary wire frame
/// with zero payload expansion.
pub fn encode_peer_delta_frame_bytes(
    frame: &PeerDeltaWireFrame,
    max_payload_bytes: u64,
) -> Result<Vec<u8>, StoreDeltaTransferError> {
    if max_payload_bytes == 0 {
        return Err(StoreDeltaTransferError::InvalidMaxPayloadBytes { max_payload_bytes });
    }
    let (tag, body) = match frame {
        PeerDeltaWireFrame::Identical => (PEER_DELTA_FRAME_TAG_IDENTICAL, Vec::new()),
        PeerDeltaWireFrame::VerifiedDelta(envelope) => {
            validate_envelope_invariants(envelope)?;
            let encoded = encode_verified_delta_body(envelope, max_payload_bytes)?;
            (PEER_DELTA_FRAME_TAG_VERIFIED_DELTA, encoded)
        }
        PeerDeltaWireFrame::FullBlob {
            target_blake3,
            fallback_reason,
            payload,
        } => {
            ensure_payload_within_bound(payload.len(), max_payload_bytes)?;
            let mut encoded = Vec::with_capacity(payload.len().saturating_add(33));
            encoded.push(encode_fallback_reason(*fallback_reason));
            encoded.extend_from_slice(target_blake3);
            encoded.extend_from_slice(payload);
            (PEER_DELTA_FRAME_TAG_FULL_BLOB, encoded)
        }
    };

    let body_len_bytes = usize_len_to_u64(body.len());
    let max_frame_bytes = max_frame_body_bytes(max_payload_bytes);
    if body_len_bytes > max_frame_bytes {
        return Err(StoreDeltaTransferError::WireFrameTooLarge {
            actual_bytes: body_len_bytes,
            max_frame_bytes,
        });
    }

    let mut framed = Vec::with_capacity(body.len().saturating_add(PEER_DELTA_FRAME_HEADER_BYTES));
    framed.extend_from_slice(&PEER_DELTA_FRAME_MAGIC);
    framed.push(tag);
    framed.extend_from_slice(&body_len_bytes.to_be_bytes());
    framed.extend_from_slice(&body);
    debug_assert_eq!(framed.len(), body.len().saturating_add(PEER_DELTA_FRAME_HEADER_BYTES));
    debug_assert_eq!(&framed[0..4], &PEER_DELTA_FRAME_MAGIC);
    Ok(framed)
}

/// Decode a compact length-prefixed binary [`PeerDeltaWireFrame`] fail-closed.
pub fn decode_peer_delta_frame_bytes(
    bytes: &[u8],
    max_payload_bytes: u64,
) -> Result<PeerDeltaWireFrame, StoreDeltaTransferError> {
    if max_payload_bytes == 0 {
        return Err(StoreDeltaTransferError::InvalidMaxPayloadBytes { max_payload_bytes });
    }
    if bytes.len() < PEER_DELTA_FRAME_HEADER_BYTES {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "peer delta wire frame shorter than header",
        });
    }
    let (tag, declared_len_bytes) = parse_frame_header(&bytes[0..PEER_DELTA_FRAME_HEADER_BYTES], max_payload_bytes)?;
    let body = &bytes[PEER_DELTA_FRAME_HEADER_BYTES..];
    if usize_len_to_u64(body.len()) != declared_len_bytes {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "peer delta wire frame body length mismatch",
        });
    }
    let frame = decode_frame_body(tag, body, max_payload_bytes)?;
    debug_assert_eq!(usize_len_to_u64(body.len()), declared_len_bytes);
    Ok(frame)
}

/// Write a framed [`PeerDeltaPullRequest`] to an async writer and flush it.
pub async fn write_peer_delta_request<W>(
    writer: &mut W,
    request: &PeerDeltaPullRequest,
) -> Result<u64, StoreDeltaTransferError>
where
    W: AsyncWrite + Unpin,
{
    let encoded = encode_peer_delta_request_bytes(request)?;
    writer.write_all(&encoded).await.map_err(|err| StoreDeltaTransferError::StoreIo(err.to_string()))?;
    writer.flush().await.map_err(|err| StoreDeltaTransferError::StoreIo(err.to_string()))?;
    let written_bytes = usize_len_to_u64(encoded.len());
    debug_assert_eq!(written_bytes, usize_len_to_u64(PEER_DELTA_REQUEST_WIRE_BYTES));
    debug_assert!(written_bytes > 0);
    Ok(written_bytes)
}

/// Read and validate a framed [`PeerDeltaPullRequest`] from an async reader.
pub async fn read_peer_delta_request<R>(reader: &mut R) -> Result<PeerDeltaPullRequest, StoreDeltaTransferError>
where R: AsyncRead + Unpin {
    let mut raw = [0u8; PEER_DELTA_REQUEST_WIRE_BYTES];
    let _read = reader.read_exact(&mut raw).await.map_err(|err| StoreDeltaTransferError::StoreIo(err.to_string()))?;
    let request = decode_peer_delta_request_bytes(&raw)?;
    debug_assert!(request.max_payload_bytes > 0);
    debug_assert!(request.min_savings_bps <= MAX_PEER_DELTA_SAVINGS_BPS);
    Ok(request)
}

/// Write a compact binary-framed [`PeerDeltaWireFrame`] to an async writer and flush it,
/// returning the exact framed byte count written to the wire.
pub async fn write_peer_delta_frame<W>(
    writer: &mut W,
    frame: &PeerDeltaWireFrame,
    max_payload_bytes: u64,
) -> Result<u64, StoreDeltaTransferError>
where
    W: AsyncWrite + Unpin,
{
    let framed = encode_peer_delta_frame_bytes(frame, max_payload_bytes)?;
    writer.write_all(&framed).await.map_err(|err| StoreDeltaTransferError::StoreIo(err.to_string()))?;
    writer.flush().await.map_err(|err| StoreDeltaTransferError::StoreIo(err.to_string()))?;
    let framed_wire_bytes = usize_len_to_u64(framed.len());
    debug_assert!(framed_wire_bytes >= usize_len_to_u64(PEER_DELTA_FRAME_HEADER_BYTES));
    debug_assert_eq!(framed_wire_bytes, usize_len_to_u64(framed.len()));
    Ok(framed_wire_bytes)
}

/// Read and decode a compact binary-framed [`PeerDeltaWireFrame`] from an async reader,
/// enforcing `max_payload_bytes` BEFORE allocating the body buffer.
pub async fn read_peer_delta_frame<R>(
    reader: &mut R,
    max_payload_bytes: u64,
) -> Result<(PeerDeltaWireFrame, u64), StoreDeltaTransferError>
where
    R: AsyncRead + Unpin,
{
    if max_payload_bytes == 0 {
        return Err(StoreDeltaTransferError::InvalidMaxPayloadBytes { max_payload_bytes });
    }
    let mut header = [0u8; PEER_DELTA_FRAME_HEADER_BYTES];
    let _read = reader
        .read_exact(&mut header)
        .await
        .map_err(|err| StoreDeltaTransferError::StoreIo(err.to_string()))?;
    let (tag, body_len_bytes) = parse_frame_header(&header, max_payload_bytes)?;
    let body_len_usize = usize::try_from(body_len_bytes).map_err(|_| StoreDeltaTransferError::WireFrameTooLarge {
        actual_bytes: body_len_bytes,
        max_frame_bytes: max_frame_body_bytes(max_payload_bytes),
    })?;
    let mut body = vec![0u8; body_len_usize];
    if !body.is_empty() {
        let _body_read = reader
            .read_exact(&mut body)
            .await
            .map_err(|err| StoreDeltaTransferError::StoreIo(err.to_string()))?;
    }
    let frame = decode_frame_body(tag, &body, max_payload_bytes)?;
    let total_framed_bytes = body_len_bytes.saturating_add(usize_len_to_u64(PEER_DELTA_FRAME_HEADER_BYTES));
    debug_assert!(total_framed_bytes >= usize_len_to_u64(PEER_DELTA_FRAME_HEADER_BYTES));
    Ok((frame, total_framed_bytes))
}

fn max_frame_body_bytes(max_payload_bytes: u64) -> u64 {
    let limit = max_payload_bytes.saturating_add(PEER_DELTA_FRAME_OVERHEAD_BYTES);
    debug_assert!(limit >= max_payload_bytes);
    debug_assert!(limit >= PEER_DELTA_FRAME_OVERHEAD_BYTES);
    limit
}

fn parse_frame_header(header: &[u8], max_payload_bytes: u64) -> Result<(u8, u64), StoreDeltaTransferError> {
    debug_assert_eq!(header.len(), PEER_DELTA_FRAME_HEADER_BYTES);
    if header[0..4] != PEER_DELTA_FRAME_MAGIC {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "invalid peer delta frame magic",
        });
    }
    let tag = header[4];
    if !matches!(
        tag,
        PEER_DELTA_FRAME_TAG_IDENTICAL | PEER_DELTA_FRAME_TAG_VERIFIED_DELTA | PEER_DELTA_FRAME_TAG_FULL_BLOB
    ) {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "unknown peer delta frame tag",
        });
    }
    let mut len_raw = [0u8; 8];
    len_raw.copy_from_slice(&header[5..13]);
    let body_len_bytes = u64::from_be_bytes(len_raw);
    let max_frame_bytes = max_frame_body_bytes(max_payload_bytes);
    if body_len_bytes > max_frame_bytes {
        return Err(StoreDeltaTransferError::WireFrameTooLarge {
            actual_bytes: body_len_bytes,
            max_frame_bytes,
        });
    }
    debug_assert!(body_len_bytes <= max_frame_bytes);
    Ok((tag, body_len_bytes))
}

fn decode_frame_body(
    tag: u8,
    body: &[u8],
    max_payload_bytes: u64,
) -> Result<PeerDeltaWireFrame, StoreDeltaTransferError> {
    match tag {
        PEER_DELTA_FRAME_TAG_IDENTICAL => {
            if !body.is_empty() {
                return Err(StoreDeltaTransferError::PeerProtocolViolation {
                    detail: "Identical frame must have empty body",
                });
            }
            debug_assert!(body.is_empty());
            Ok(PeerDeltaWireFrame::Identical)
        }
        PEER_DELTA_FRAME_TAG_VERIFIED_DELTA => {
            let envelope = decode_verified_delta_body(body, max_payload_bytes)?;
            Ok(PeerDeltaWireFrame::VerifiedDelta(envelope))
        }
        PEER_DELTA_FRAME_TAG_FULL_BLOB => decode_full_blob_body(body, max_payload_bytes),
        _ => Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "unknown peer delta frame tag",
        }),
    }
}

fn decode_full_blob_body(body: &[u8], max_payload_bytes: u64) -> Result<PeerDeltaWireFrame, StoreDeltaTransferError> {
    if body.len() < 33 {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "FullBlob frame body shorter than 33-byte header",
        });
    }
    let fallback_reason = decode_fallback_reason(body[0])?;
    let mut target_blake3 = [0u8; 32];
    target_blake3.copy_from_slice(&body[1..33]);
    let payload_slice = &body[33..];
    ensure_payload_within_bound(payload_slice.len(), max_payload_bytes)?;
    debug_assert!(usize_len_to_u64(payload_slice.len()) <= max_payload_bytes);
    Ok(PeerDeltaWireFrame::FullBlob {
        target_blake3,
        fallback_reason,
        payload: payload_slice.to_vec(),
    })
}

fn encode_fallback_reason(reason: PeerDeltaFallbackReason) -> u8 {
    match reason {
        PeerDeltaFallbackReason::NoLocalBase => PEER_DELTA_FALLBACK_TAG_NO_LOCAL_BASE,
        PeerDeltaFallbackReason::BaseUnavailable => PEER_DELTA_FALLBACK_TAG_BASE_UNAVAILABLE,
        PeerDeltaFallbackReason::BelowSavingsThreshold => PEER_DELTA_FALLBACK_TAG_BELOW_SAVINGS_THRESHOLD,
    }
}

fn decode_fallback_reason(tag: u8) -> Result<PeerDeltaFallbackReason, StoreDeltaTransferError> {
    match tag {
        PEER_DELTA_FALLBACK_TAG_NO_LOCAL_BASE => Ok(PeerDeltaFallbackReason::NoLocalBase),
        PEER_DELTA_FALLBACK_TAG_BASE_UNAVAILABLE => Ok(PeerDeltaFallbackReason::BaseUnavailable),
        PEER_DELTA_FALLBACK_TAG_BELOW_SAVINGS_THRESHOLD => Ok(PeerDeltaFallbackReason::BelowSavingsThreshold),
        _ => Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "unknown peer delta fallback reason tag",
        }),
    }
}

fn encode_verified_delta_body(
    envelope: &StoreDeltaTransferEnvelope,
    max_payload_bytes: u64,
) -> Result<Vec<u8>, StoreDeltaTransferError> {
    if envelope.delta.recipe.len() > MAX_PEER_DELTA_RECIPE_ENTRIES {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "delta recipe entry count exceeds maximum bound",
        });
    }
    if envelope.delta.transmitted_chunks.len() > MAX_PEER_DELTA_RECIPE_ENTRIES {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "delta transmitted chunk count exceeds maximum bound",
        });
    }
    ensure_payload_within_bound(envelope.delta.expected_total_bytes, max_payload_bytes)?;

    let mut out = Vec::with_capacity(
        170usize
            .saturating_add(envelope.delta.recipe.len().saturating_mul(40))
            .saturating_add(usize::try_from(envelope.wire_bytes).unwrap_or(0)),
    );
    out.extend_from_slice(&envelope.source_blake3);
    out.extend_from_slice(&envelope.target_blake3);
    out.extend_from_slice(&envelope.delta.chunk_merkle_root);
    out.extend_from_slice(&usize_len_to_u64(envelope.delta.config.min_size).to_be_bytes());
    out.extend_from_slice(&usize_len_to_u64(envelope.delta.config.avg_size).to_be_bytes());
    out.extend_from_slice(&usize_len_to_u64(envelope.delta.config.max_size).to_be_bytes());
    out.extend_from_slice(&usize_len_to_u64(envelope.delta.expected_total_bytes).to_be_bytes());
    out.extend_from_slice(&envelope.wire_bytes.to_be_bytes());
    out.extend_from_slice(&envelope.reused_bytes.to_be_bytes());
    out.extend_from_slice(&envelope.delta.stats.reused_chunks.to_be_bytes());
    out.extend_from_slice(&envelope.delta.stats.transferred_chunks.to_be_bytes());
    out.extend_from_slice(&envelope.savings_bps.to_be_bytes());

    let recipe_count =
        u32::try_from(envelope.delta.recipe.len()).map_err(|_| StoreDeltaTransferError::PeerProtocolViolation {
            detail: "delta recipe entry count overflows u32",
        })?;
    out.extend_from_slice(&recipe_count.to_be_bytes());
    for entry in &envelope.delta.recipe {
        out.extend_from_slice(&entry.digest);
        out.extend_from_slice(&usize_len_to_u64(entry.len).to_be_bytes());
    }

    let tx_count = u32::try_from(envelope.delta.transmitted_chunks.len()).map_err(|_| {
        StoreDeltaTransferError::PeerProtocolViolation {
            detail: "delta transmitted chunk count overflows u32",
        }
    })?;
    out.extend_from_slice(&tx_count.to_be_bytes());
    for chunk in &envelope.delta.transmitted_chunks {
        let chunk_len =
            u32::try_from(chunk.bytes.len()).map_err(|_| StoreDeltaTransferError::PeerProtocolViolation {
                detail: "transmitted chunk byte length overflows u32",
            })?;
        out.extend_from_slice(&chunk.digest);
        out.extend_from_slice(&chunk_len.to_be_bytes());
        out.extend_from_slice(&chunk.bytes);
    }
    debug_assert!(out.len() >= 170);
    Ok(out)
}

struct WireCursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> WireCursor<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    const fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.offset)
    }

    fn take_slice(&mut self, len_bytes: usize) -> Result<&'a [u8], StoreDeltaTransferError> {
        let end = self.offset.checked_add(len_bytes).ok_or(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "peer delta wire cursor overflow",
        })?;
        if end > self.bytes.len() {
            return Err(StoreDeltaTransferError::PeerProtocolViolation {
                detail: "peer delta wire frame truncated",
            });
        }
        let slice = &self.bytes[self.offset..end];
        self.offset = end;
        debug_assert_eq!(slice.len(), len_bytes);
        debug_assert!(self.offset <= self.bytes.len());
        Ok(slice)
    }

    fn take_digest(&mut self) -> Result<[u8; 32], StoreDeltaTransferError> {
        let slice = self.take_slice(32)?;
        let mut digest = [0u8; 32];
        digest.copy_from_slice(slice);
        Ok(digest)
    }

    fn take_u64(&mut self) -> Result<u64, StoreDeltaTransferError> {
        let slice = self.take_slice(8)?;
        let mut raw = [0u8; 8];
        raw.copy_from_slice(slice);
        Ok(u64::from_be_bytes(raw))
    }

    fn take_u32(&mut self) -> Result<u32, StoreDeltaTransferError> {
        let slice = self.take_slice(4)?;
        let mut raw = [0u8; 4];
        raw.copy_from_slice(slice);
        Ok(u32::from_be_bytes(raw))
    }

    fn take_u16(&mut self) -> Result<u16, StoreDeltaTransferError> {
        let slice = self.take_slice(2)?;
        let mut raw = [0u8; 2];
        raw.copy_from_slice(slice);
        Ok(u16::from_be_bytes(raw))
    }
}

fn u64_to_bounded_usize(value: u64, detail: &'static str) -> Result<usize, StoreDeltaTransferError> {
    usize::try_from(value).map_err(|_| StoreDeltaTransferError::PeerProtocolViolation { detail })
}

fn decode_verified_delta_body(
    body: &[u8],
    max_payload_bytes: u64,
) -> Result<StoreDeltaTransferEnvelope, StoreDeltaTransferError> {
    let mut cursor = WireCursor::new(body);
    let source_blake3 = cursor.take_digest()?;
    let target_blake3 = cursor.take_digest()?;
    let chunk_merkle_root = cursor.take_digest()?;
    let min_size = u64_to_bounded_usize(cursor.take_u64()?, "invalid FastCDC min_size")?;
    let avg_size = u64_to_bounded_usize(cursor.take_u64()?, "invalid FastCDC avg_size")?;
    let max_size = u64_to_bounded_usize(cursor.take_u64()?, "invalid FastCDC max_size")?;
    let expected_total_u64 = cursor.take_u64()?;
    if expected_total_u64 > max_payload_bytes {
        return Err(StoreDeltaTransferError::PayloadTooLarge {
            actual_bytes: expected_total_u64,
            max_payload_bytes,
        });
    }
    let expected_total_bytes = u64_to_bounded_usize(expected_total_u64, "invalid expected_total_bytes")?;
    let wire_bytes = cursor.take_u64()?;
    let reused_bytes = cursor.take_u64()?;
    let reused_chunks = cursor.take_u64()?;
    let transferred_chunks = cursor.take_u64()?;
    let savings_bps = cursor.take_u16()?;

    let recipe = decode_recipe_entries(&mut cursor)?;
    let transmitted_chunks = decode_transmitted_chunks(&mut cursor, max_payload_bytes)?;
    if cursor.remaining() != 0 {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "trailing bytes after VerifiedDelta frame body",
        });
    }
    debug_assert_eq!(cursor.remaining(), 0);

    let envelope = StoreDeltaTransferEnvelope {
        delta: VerifiedChunkDelta {
            config: FastCdcConfig {
                min_size,
                avg_size,
                max_size,
            },
            recipe,
            transmitted_chunks,
            chunk_merkle_root,
            expected_root_digest: target_blake3,
            expected_total_bytes,
            stats: ChunkDeltaStats {
                reused_chunks,
                transferred_chunks,
                reused_bytes,
                transferred_bytes: wire_bytes,
                savings_bps,
            },
        },
        source_blake3,
        target_blake3,
        wire_bytes,
        reused_bytes,
        savings_bps,
    };
    validate_envelope_invariants(&envelope)?;
    Ok(envelope)
}

fn decode_recipe_entries(cursor: &mut WireCursor<'_>) -> Result<Vec<ChunkRecipeEntry>, StoreDeltaTransferError> {
    let recipe_count_u32 = cursor.take_u32()?;
    let recipe_count =
        usize::try_from(recipe_count_u32).map_err(|_| StoreDeltaTransferError::PeerProtocolViolation {
            detail: "recipe count exceeds platform capacity",
        })?;
    if recipe_count > MAX_PEER_DELTA_RECIPE_ENTRIES {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "delta recipe entry count exceeds maximum bound",
        });
    }
    let min_required_bytes = recipe_count.saturating_mul(40);
    if min_required_bytes > cursor.remaining() {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "peer delta recipe truncated",
        });
    }
    let mut recipe = Vec::with_capacity(recipe_count);
    for _ in 0..recipe_count {
        let digest = cursor.take_digest()?;
        let len = u64_to_bounded_usize(cursor.take_u64()?, "invalid recipe chunk length")?;
        recipe.push(ChunkRecipeEntry { digest, len });
    }
    debug_assert_eq!(recipe.len(), recipe_count);
    Ok(recipe)
}

fn decode_transmitted_chunks(
    cursor: &mut WireCursor<'_>,
    max_payload_bytes: u64,
) -> Result<Vec<TransmittedChunk>, StoreDeltaTransferError> {
    let tx_count_u32 = cursor.take_u32()?;
    let tx_count = usize::try_from(tx_count_u32).map_err(|_| StoreDeltaTransferError::PeerProtocolViolation {
        detail: "transmitted chunk count exceeds platform capacity",
    })?;
    if tx_count > MAX_PEER_DELTA_RECIPE_ENTRIES {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "delta transmitted chunk count exceeds maximum bound",
        });
    }
    let min_required_bytes = tx_count.saturating_mul(36);
    if min_required_bytes > cursor.remaining() {
        return Err(StoreDeltaTransferError::PeerProtocolViolation {
            detail: "peer delta transmitted chunks truncated",
        });
    }
    let mut chunks = Vec::with_capacity(tx_count);
    let mut total_chunk_bytes = 0u64;
    for _ in 0..tx_count {
        let digest = cursor.take_digest()?;
        let chunk_len_u32 = cursor.take_u32()?;
        total_chunk_bytes = total_chunk_bytes.saturating_add(u64::from(chunk_len_u32));
        if total_chunk_bytes > max_payload_bytes {
            return Err(StoreDeltaTransferError::PayloadTooLarge {
                actual_bytes: total_chunk_bytes,
                max_payload_bytes,
            });
        }
        let chunk_len = usize::try_from(chunk_len_u32).map_err(|_| StoreDeltaTransferError::PeerProtocolViolation {
            detail: "chunk length exceeds platform capacity",
        })?;
        let chunk_bytes = cursor.take_slice(chunk_len)?.to_vec();
        chunks.push(TransmittedChunk {
            digest,
            bytes: chunk_bytes,
        });
    }
    debug_assert_eq!(chunks.len(), tx_count);
    debug_assert!(total_chunk_bytes <= max_payload_bytes);
    Ok(chunks)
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

    const HALF_MIB: usize = 512 * 1024;

    #[tokio::test]
    async fn peer_delta_512kib_single_byte_mutation_over_async_stream_transfers_under_4_percent() {
        let base_payload = deterministic_store_payload(HALF_MIB, 0x3101_0000_0000_0001);
        let mut target_payload = base_payload.clone();
        target_payload[HALF_MIB / 2] ^= 0x01;

        let base_digest = *blake3::hash(&base_payload).as_bytes();
        let target_digest = *blake3::hash(&target_payload).as_bytes();
        let request = PeerDeltaPullRequest::new(target_digest, Some(base_digest));
        let negotiator = FastCdcPeerDeltaNegotiator::small_4k();

        let (mut client_stream, mut server_stream) = tokio::io::duplex(256 * 1024);
        let server_base = base_payload.clone();
        let server_target = target_payload.clone();
        let server_task = tokio::spawn(async move {
            let req = read_peer_delta_request(&mut server_stream).await.expect("server read request");
            let frame = negotiator
                .serve_bytes(&req, &server_target, Some(&server_base))
                .expect("server negotiate verified delta");
            write_peer_delta_frame(&mut server_stream, &frame, req.max_payload_bytes)
                .await
                .expect("server write framed delta")
        });

        let (outcome, framed_wire_bytes) = negotiator
            .pull_over_stream(&mut client_stream, &request, Some(&base_payload))
            .await
            .expect("client pull over async stream must succeed");
        let server_written_bytes = server_task.await.expect("server task join");

        assert_eq!(framed_wire_bytes, server_written_bytes);
        assert_eq!(outcome.payload, target_payload);
        assert_eq!(*blake3::hash(&outcome.payload).as_bytes(), target_digest);
        assert_eq!(outcome.telemetry.mode, PeerDeltaTransferMode::VerifiedDelta);
        assert_eq!(outcome.telemetry.target_blake3, target_digest);
        assert_eq!(outcome.telemetry.base_blake3, Some(base_digest));
        assert_eq!(outcome.telemetry.target_bytes, HALF_MIB as u64);
        assert_eq!(outcome.telemetry.fallback_reason, None);
        assert!(
            outcome.telemetry.wire_bytes * 25 < HALF_MIB as u64,
            "expected < 4% raw delta wire bytes on 512 KiB 1-byte mutation, got {} / {} bytes ({} bps saved)",
            outcome.telemetry.wire_bytes,
            HALF_MIB,
            outcome.telemetry.savings_bps,
        );
        assert!(
            framed_wire_bytes * 25 < HALF_MIB as u64,
            "expected < 4% framed wire bytes on 512 KiB 1-byte mutation, got {} / {} bytes",
            framed_wire_bytes,
            HALF_MIB,
        );
        assert!(outcome.telemetry.savings_bps >= 9_600);
        println!(
            "crunch-delta async stream 512KiB 1-byte mutation: target_bytes={} raw_wire_bytes={} ({:.2}%) framed_wire_bytes={} ({:.2}%) savings_bps={}",
            outcome.telemetry.target_bytes,
            outcome.telemetry.wire_bytes,
            (outcome.telemetry.wire_bytes as f64 / outcome.telemetry.target_bytes as f64) * 100.0,
            framed_wire_bytes,
            (framed_wire_bytes as f64 / outcome.telemetry.target_bytes as f64) * 100.0,
            outcome.telemetry.savings_bps,
        );
    }

    #[tokio::test]
    async fn peer_delta_absent_base_and_no_local_base_trigger_clean_full_blob_fallback() {
        let base_payload = deterministic_store_payload(256 * 1024, 0x3102_0000_0000_0002);
        let target_payload = deterministic_store_payload(256 * 1024, 0x3102_0000_0000_0099);
        let base_digest = *blake3::hash(&base_payload).as_bytes();
        let target_digest = *blake3::hash(&target_payload).as_bytes();
        let negotiator = FastCdcPeerDeltaNegotiator::default_16k();

        // 1. Receiver advertises base_digest, sender lacks it -> BaseUnavailable.
        let request_missing_base = PeerDeltaPullRequest::new(target_digest, Some(base_digest));
        let (mut client_a, mut server_a) = tokio::io::duplex(512 * 1024);
        let target_a = target_payload.clone();
        let server_a_task = tokio::spawn(async move {
            let req = read_peer_delta_request(&mut server_a).await.expect("read req");
            let frame = negotiator.serve_bytes(&req, &target_a, None).expect("serve fallback");
            write_peer_delta_frame(&mut server_a, &frame, req.max_payload_bytes).await.expect("write fallback")
        });
        let (outcome_a, _) = negotiator
            .pull_over_stream(&mut client_a, &request_missing_base, Some(&base_payload))
            .await
            .expect("absent base fallback must succeed");
        let _ = server_a_task.await.expect("join server_a");
        assert_eq!(outcome_a.payload, target_payload);
        assert_eq!(outcome_a.telemetry.mode, PeerDeltaTransferMode::FullBlob);
        assert_eq!(outcome_a.telemetry.fallback_reason, Some(PeerDeltaFallbackReason::BaseUnavailable));
        assert_eq!(outcome_a.telemetry.wire_bytes, target_payload.len() as u64);
        assert_eq!(outcome_a.telemetry.savings_bps, 0);

        // 2. Receiver offers no base -> NoLocalBase.
        let request_no_base = PeerDeltaPullRequest::new(target_digest, None);
        let (mut client_b, mut server_b) = tokio::io::duplex(512 * 1024);
        let target_b = target_payload.clone();
        let server_b_task = tokio::spawn(async move {
            let req = read_peer_delta_request(&mut server_b).await.expect("read req");
            let frame = negotiator.serve_bytes(&req, &target_b, None).expect("serve full blob");
            write_peer_delta_frame(&mut server_b, &frame, req.max_payload_bytes).await.expect("write full blob")
        });
        let (outcome_b, _) = negotiator
            .pull_over_stream(&mut client_b, &request_no_base, None)
            .await
            .expect("no-local-base fallback must succeed");
        let _ = server_b_task.await.expect("join server_b");
        assert_eq!(outcome_b.payload, target_payload);
        assert_eq!(outcome_b.telemetry.mode, PeerDeltaTransferMode::FullBlob);
        assert_eq!(outcome_b.telemetry.fallback_reason, Some(PeerDeltaFallbackReason::NoLocalBase));
        assert_eq!(outcome_b.telemetry.wire_bytes, target_payload.len() as u64);
    }

    #[tokio::test]
    async fn peer_delta_unbeneficial_random_payload_triggers_below_savings_threshold_fallback() {
        let base_payload = deterministic_store_payload(HALF_MIB, 0x3103_0000_0000_0001);
        let target_payload = deterministic_store_payload(HALF_MIB, 0x3103_0000_0000_0002);
        let base_digest = *blake3::hash(&base_payload).as_bytes();
        let target_digest = *blake3::hash(&target_payload).as_bytes();
        let request = PeerDeltaPullRequest::new(target_digest, Some(base_digest));
        let negotiator = FastCdcPeerDeltaNegotiator::default_16k();

        let (mut client_stream, mut server_stream) = tokio::io::duplex(1024 * 1024);
        let server_base = base_payload.clone();
        let server_target = target_payload.clone();
        let server_task = tokio::spawn(async move {
            let req = read_peer_delta_request(&mut server_stream).await.expect("read req");
            let frame = negotiator.serve_bytes(&req, &server_target, Some(&server_base)).expect("serve bytes");
            write_peer_delta_frame(&mut server_stream, &frame, req.max_payload_bytes)
                .await
                .expect("write frame")
        });

        let (outcome, _) = negotiator
            .pull_over_stream(&mut client_stream, &request, Some(&base_payload))
            .await
            .expect("below-savings fallback must succeed");
        let _ = server_task.await.expect("server join");

        assert_eq!(outcome.payload, target_payload);
        assert_eq!(*blake3::hash(&outcome.payload).as_bytes(), target_digest);
        assert_eq!(outcome.telemetry.mode, PeerDeltaTransferMode::FullBlob);
        assert_eq!(outcome.telemetry.fallback_reason, Some(PeerDeltaFallbackReason::BelowSavingsThreshold));
        assert_eq!(outcome.telemetry.wire_bytes, HALF_MIB as u64);
        assert_eq!(outcome.telemetry.savings_bps, 0);
    }

    #[tokio::test]
    async fn peer_delta_identical_base_fast_path_transfers_zero_payload_bytes() {
        let payload = deterministic_store_payload(256 * 1024, 0x3104_0000_0000_0004);
        let digest = *blake3::hash(&payload).as_bytes();
        let request = PeerDeltaPullRequest::new(digest, Some(digest));
        let negotiator = FastCdcPeerDeltaNegotiator::default_16k();

        let (mut client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);
        let server_payload = payload.clone();
        let server_task = tokio::spawn(async move {
            let req = read_peer_delta_request(&mut server_stream).await.expect("read req");
            let frame = negotiator.serve_bytes(&req, &server_payload, None).expect("serve identical");
            assert_eq!(frame, PeerDeltaWireFrame::Identical);
            write_peer_delta_frame(&mut server_stream, &frame, req.max_payload_bytes)
                .await
                .expect("write identical")
        });

        let (outcome, framed_wire_bytes) = negotiator
            .pull_over_stream(&mut client_stream, &request, Some(&payload))
            .await
            .expect("identical fast-path must succeed");
        let _ = server_task.await.expect("server join");

        assert_eq!(framed_wire_bytes, PEER_DELTA_FRAME_HEADER_BYTES as u64);
        assert_eq!(outcome.payload, payload);
        assert_eq!(outcome.telemetry.mode, PeerDeltaTransferMode::Identical);
        assert_eq!(outcome.telemetry.wire_bytes, 0);
        assert_eq!(outcome.telemetry.target_bytes, payload.len() as u64);
        assert_eq!(outcome.telemetry.savings_bps, MAX_PEER_DELTA_SAVINGS_BPS);
        assert_eq!(outcome.telemetry.fallback_reason, None);
    }

    #[tokio::test]
    async fn peer_delta_one_bit_wire_tamper_and_protocol_violations_fail_closed() {
        let base_payload = deterministic_store_payload(256 * 1024, 0x3105_0000_0000_0005);
        let mut target_payload = base_payload.clone();
        target_payload[128 * 1024] ^= 0x33;
        let base_digest = *blake3::hash(&base_payload).as_bytes();
        let target_digest = *blake3::hash(&target_payload).as_bytes();
        let request = PeerDeltaPullRequest::new(target_digest, Some(base_digest));
        let negotiator = FastCdcPeerDeltaNegotiator::small_4k();

        // 1. 1-bit wire tamper inside VerifiedDelta chunk bytes over async stream fails closed.
        let delta_frame =
            negotiator.serve_bytes(&request, &target_payload, Some(&base_payload)).expect("plan verified delta");
        assert!(matches!(delta_frame, PeerDeltaWireFrame::VerifiedDelta(_)));
        let mut tampered_delta_wire =
            encode_peer_delta_frame_bytes(&delta_frame, request.max_payload_bytes).expect("encode delta frame");
        let last_idx = tampered_delta_wire.len() - 1;
        tampered_delta_wire[last_idx] ^= 0x01;

        let (mut client_delta, mut server_delta) = tokio::io::duplex(256 * 1024);
        let server_delta_task = tokio::spawn(async move {
            let _req = read_peer_delta_request(&mut server_delta).await.expect("read req");
            server_delta.write_all(&tampered_delta_wire).await.expect("write tampered delta");
            server_delta.flush().await.expect("flush tampered delta");
        });
        let delta_err = negotiator
            .pull_over_stream(&mut client_delta, &request, Some(&base_payload))
            .await
            .expect_err("1-bit wire tamper in VerifiedDelta must fail closed");
        server_delta_task.await.expect("join server_delta");
        assert!(matches!(
            delta_err,
            StoreDeltaTransferError::DeltaVerification(DeltaVerifyError::ChunkDigestMismatch { .. })
        ));

        // 2. 1-bit wire tamper inside FullBlob payload over async stream fails closed.
        let full_frame = negotiator.serve_bytes(&request, &target_payload, None).expect("plan full blob fallback");
        assert!(matches!(full_frame, PeerDeltaWireFrame::FullBlob { .. }));
        let mut tampered_full_wire =
            encode_peer_delta_frame_bytes(&full_frame, request.max_payload_bytes).expect("encode full frame");
        let full_last_idx = tampered_full_wire.len() - 1;
        tampered_full_wire[full_last_idx] ^= 0x80;

        let (mut client_full, mut server_full) = tokio::io::duplex(512 * 1024);
        let server_full_task = tokio::spawn(async move {
            let _req = read_peer_delta_request(&mut server_full).await.expect("read req");
            server_full.write_all(&tampered_full_wire).await.expect("write tampered full");
            server_full.flush().await.expect("flush tampered full");
        });
        let full_err = negotiator
            .pull_over_stream(&mut client_full, &request, Some(&base_payload))
            .await
            .expect_err("1-bit wire tamper in FullBlob must fail closed");
        server_full_task.await.expect("join server_full");
        assert!(matches!(
            full_err,
            StoreDeltaTransferError::TargetDigestMismatch { expected, .. } if expected == target_digest
        ));

        // 3. Oversized frame length header rejected before allocation (WireFrameTooLarge).
        let mut huge_header = [0u8; PEER_DELTA_FRAME_HEADER_BYTES];
        huge_header[0..4].copy_from_slice(&PEER_DELTA_FRAME_MAGIC);
        huge_header[4] = PEER_DELTA_FRAME_TAG_FULL_BLOB;
        huge_header[5..13].copy_from_slice(&u64::MAX.to_be_bytes());
        let huge_err = decode_peer_delta_frame_bytes(&huge_header, 1024).expect_err("oversized frame must fail");
        assert!(matches!(huge_err, StoreDeltaTransferError::WireFrameTooLarge { .. }));

        // 4. Protocol violations: Identical when base != target, or VerifiedDelta when no base offered.
        assert_eq!(
            negotiator.receive_frame(&request, Some(&base_payload), &PeerDeltaWireFrame::Identical),
            Err(StoreDeltaTransferError::PeerProtocolViolation {
                detail: "sender replied Identical when base_digest != target_digest",
            })
        );
        let no_base_req = PeerDeltaPullRequest::new(target_digest, None);
        assert_eq!(
            negotiator.receive_frame(&no_base_req, None, &delta_frame),
            Err(StoreDeltaTransferError::PeerProtocolViolation {
                detail: "sender replied VerifiedDelta when receiver offered no base_digest",
            })
        );
    }
}
