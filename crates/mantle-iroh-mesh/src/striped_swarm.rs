#![forbid(unsafe_code)]
//! Leap 2 — Multi-Peer Striped Bao Swarming, Hedged QUIC Racing & Byzantine Peer Rejection.
//!
//! Partitions a target blob (`0..total_bytes`) into disjoint 16 KiB-aligned Bao chunk stripes,
//! schedules concurrent QUIC range fetches across healthy peers ranked by an EWMA latency +
//! penalty [`SwarmPeerScoreboard`], races hedged tail-chunk copies past the adaptive p95 /
//! configured hedge deadline, permanently quarantines any peer returning a Bao-mismatched
//! chunk, and seals the fully verified payload inside the linear [`VerifiedSwarmAssembly`]
//! witness.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fmt;
use std::pin::pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use iroh::Endpoint;
use iroh::EndpointAddr;
use iroh::EndpointId;
use iroh_blobs::BlobFormat;
use iroh_blobs::Hash;
use iroh_blobs::ticket::BlobTicket;
use mantle_store_contract::Blake3Hex;
use serde::Deserialize;
use serde::Serialize;
use tokio::task::JoinSet;
use tokio::time::sleep;

use crate::bao_range_stream::BAO_CHUNK_GROUP_BYTES;
use crate::bao_range_stream::BaoRangeError;
use crate::bao_range_stream::fetch_bao_verified_byte_range_with_endpoint_timeout;
use crate::parse_blake3_hex;

/// Canonical Bao chunk-group alignment in bytes (16 KiB, matching `IROH_BLOCK_SIZE`).
pub const SWARM_CHUNK_GROUP_BYTES: u64 = BAO_CHUNK_GROUP_BYTES;

/// Hard upper bound on a single striped swarm assembly in bytes (256 MiB).
pub const MAX_SWARM_BLOB_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum number of 16 KiB Bao chunk groups representable in one [`HaveChunkBitmap`].
pub const MAX_SWARM_CHUNK_GROUPS: u64 = MAX_SWARM_BLOB_BYTES / SWARM_CHUNK_GROUP_BYTES;

/// Default number of 16 KiB chunk groups per disjoint stripe (`1` = 16 KiB).
pub const DEFAULT_SWARM_CHUNK_GROUPS_PER_STRIPE: u64 = 1;

/// Default maximum number of concurrent striped QUIC range fetches.
pub const DEFAULT_SWARM_MAX_CONCURRENCY: usize = 8;

/// Default hedge deadline before racing a stalled stripe against the fastest alternate peer.
pub const DEFAULT_SWARM_HEDGE_DELAY: Duration = Duration::from_millis(75);

/// Lower bound for adaptive p95 hedge deadlines so healthy local peers are not over-hedged.
pub const MIN_ADAPTIVE_HEDGE_DELAY: Duration = Duration::from_millis(10);

/// Default per-attempt QUIC transfer timeout for a single stripe fetch.
pub const DEFAULT_SWARM_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default maximum retry rounds per stripe across healthy peers.
pub const DEFAULT_SWARM_MAX_STRIPE_ATTEMPTS: usize = 4;

/// Default EWMA smoothing factor (`alpha`) for peer latency scoring.
pub const DEFAULT_EWMA_ALPHA: f64 = 0.30;

/// Default neutral initial latency prior (in milliseconds) for untried healthy peers.
pub const DEFAULT_INITIAL_LATENCY_MS: f64 = 25.0;

/// Default score penalty (in milliseconds) added per transient fetch error.
pub const DEFAULT_ERROR_PENALTY_MS: f64 = 250.0;

/// Default score penalty (in milliseconds) added per stall / hedged loss / timeout.
pub const DEFAULT_TIMEOUT_PENALTY_MS: f64 = 750.0;

const LATENCY_WINDOW_CAPACITY: usize = 64;
const MIN_P95_SAMPLES: usize = 4;
const MIN_SAMPLE_LATENCY_MS: f64 = 0.1;

/// Sealed linear witness proving every 16 KiB-aligned Bao chunk stripe covering
/// `0..total_bytes` was cryptographically verified against `root_digest` AND full root
/// BLAKE3 equality was re-verified before sealing.
///
/// # Unforgeability Invariants
///
/// 1. Direct struct-literal construction is rejected (all fields are private):
/// ```compile_fail
/// use mantle_iroh_mesh::Blake3Hex;
/// use mantle_iroh_mesh::striped_swarm::VerifiedSwarmAssembly;
///
/// let root_digest = Blake3Hex::from_bytes(&[0u8; 32]);
/// let _forged = VerifiedSwarmAssembly {
///     root_digest,
///     total_bytes: 0,
///     assembled_bytes: Vec::new(),
///     chunks_verified: 0,
///     peers_used: 0,
///     hedged_wins: 0,
///     byzantine_rejections: 0,
/// };
/// ```
///
/// 2. No public `new` constructor exists:
/// ```compile_fail
/// use mantle_iroh_mesh::striped_swarm::VerifiedSwarmAssembly;
///
/// let _forged = VerifiedSwarmAssembly::new();
/// ```
///
/// 3. Linear ownership: `Clone` is not implemented:
/// ```compile_fail
/// use mantle_iroh_mesh::striped_swarm::VerifiedSwarmAssembly;
///
/// fn assert_clone<T: Clone>() {}
/// assert_clone::<VerifiedSwarmAssembly>();
/// ```
///
/// 4. `Default` construction is rejected:
/// ```compile_fail
/// use mantle_iroh_mesh::striped_swarm::VerifiedSwarmAssembly;
///
/// let _forged = VerifiedSwarmAssembly::default();
/// ```
///
/// 5. Deserialization forgery is rejected (`serde::Deserialize` is not implemented):
/// ```compile_fail
/// use mantle_iroh_mesh::striped_swarm::VerifiedSwarmAssembly;
///
/// fn assert_deserialize<'de, T: serde::Deserialize<'de>>() {}
/// assert_deserialize::<VerifiedSwarmAssembly>();
/// ```
#[derive(Debug, Eq, PartialEq)]
pub struct VerifiedSwarmAssembly {
    root_digest: mantle_store_contract::Blake3Hex,
    total_bytes: u64,
    assembled_bytes: Vec<u8>,
    chunks_verified: u64,
    peers_used: usize,
    hedged_wins: u64,
    byzantine_rejections: u64,
}

impl VerifiedSwarmAssembly {
    /// Canonical lowercase 64-hex BLAKE3 root digest verified for this assembly.
    #[must_use]
    pub fn root_digest(&self) -> &Blake3Hex {
        &self.root_digest
    }

    /// Total verified byte length of the assembled blob.
    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Borrow the verified assembled blob bytes.
    #[must_use]
    pub fn assembled_bytes(&self) -> &[u8] {
        &self.assembled_bytes
    }

    /// Consume the linear witness and take ownership of the verified blob bytes.
    #[must_use]
    pub fn into_assembled_bytes(self) -> Vec<u8> {
        self.assembled_bytes
    }

    /// Number of 16 KiB Bao chunk groups cryptographically verified during assembly.
    #[must_use]
    pub const fn chunks_verified(&self) -> u64 {
        self.chunks_verified
    }

    /// Number of distinct healthy peers that contributed at least one verified stripe.
    #[must_use]
    pub const fn peers_used(&self) -> usize {
        self.peers_used
    }

    /// Number of stripes completed by a hedged alternate racer beating a stalled primary.
    #[must_use]
    pub const fn hedged_wins(&self) -> u64 {
        self.hedged_wins
    }

    /// Number of Byzantine / Bao-mismatched chunk responses rejected and quarantined.
    #[must_use]
    pub const fn byzantine_rejections(&self) -> u64 {
        self.byzantine_rejections
    }
}

/// Fail-closed error returned by [`striped_swarm_fetch_verified`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StripedSwarmError {
    InvalidConfig {
        detail: String,
    },
    BlobTooLarge {
        requested: u64,
        max: u64,
    },
    NoPeersAvailable,
    NoHealthyPeers {
        stripe_index: u64,
        byzantine_rejections: u64,
        detail: String,
    },
    RootDigestMismatch {
        expected: Blake3Hex,
        actual: Blake3Hex,
    },
    IncompleteAssembly {
        verified_stripes: u64,
        expected_stripes: u64,
    },
    WorkerPanicked {
        detail: String,
    },
}

impl fmt::Display for StripedSwarmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { detail } => write!(f, "invalid striped swarm config: {detail}"),
            Self::BlobTooLarge { requested, max } => {
                write!(f, "swarm blob size {requested} exceeds max bound {max} bytes")
            }
            Self::NoPeersAvailable => write!(f, "no swarm peers supplied for striped fetch"),
            Self::NoHealthyPeers {
                stripe_index,
                byzantine_rejections,
                detail,
            } => write!(
                f,
                "no healthy peers available for stripe {stripe_index} (byzantine_rejections={byzantine_rejections}): {detail}"
            ),
            Self::RootDigestMismatch { expected, actual } => {
                write!(f, "swarm root BLAKE3 mismatch: expected '{expected}', computed '{actual}'")
            }
            Self::IncompleteAssembly {
                verified_stripes,
                expected_stripes,
            } => write!(
                f,
                "incomplete striped swarm assembly: verified {verified_stripes} of {expected_stripes} stripes"
            ),
            Self::WorkerPanicked { detail } => write!(f, "striped swarm worker failed: {detail}"),
        }
    }
}

impl std::error::Error for StripedSwarmError {}

/// Compact `u64`-word bitmask advertising which 16 KiB Bao chunk groups a peer holds.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HaveChunkBitmap {
    total_chunks: u64,
    words: Vec<u64>,
}

impl HaveChunkBitmap {
    /// Allocate an empty bitmap covering `total_chunks` 16 KiB chunk groups (clamped to
    /// [`MAX_SWARM_CHUNK_GROUPS`]).
    #[must_use]
    pub fn empty(total_chunks: u64) -> Self {
        let clamped = total_chunks.min(MAX_SWARM_CHUNK_GROUPS);
        let word_count = Self::word_count_for(clamped);
        Self {
            total_chunks: clamped,
            words: vec![0u64; word_count],
        }
    }

    /// Allocate a complete bitmap marking all `0..total_chunks` chunk groups available.
    #[must_use]
    pub fn full(total_chunks: u64) -> Self {
        let clamped = total_chunks.min(MAX_SWARM_CHUNK_GROUPS);
        let word_count = Self::word_count_for(clamped);
        let mut words = vec![u64::MAX; word_count];
        Self::mask_trailing_bits(clamped, &mut words);
        Self {
            total_chunks: clamped,
            words,
        }
    }

    /// Construct a full bitmap sized for a blob of `blob_bytes` bytes.
    #[must_use]
    pub fn full_for_blob_bytes(blob_bytes: u64) -> Self {
        Self::full(chunk_groups_for_blob_bytes(blob_bytes))
    }

    /// Construct a validated bitmap from raw `u64` words, masking any unused high bits.
    #[must_use]
    pub fn from_words(total_chunks: u64, mut words: Vec<u64>) -> Self {
        let clamped = total_chunks.min(MAX_SWARM_CHUNK_GROUPS);
        let expected_words = Self::word_count_for(clamped);
        words.resize(expected_words, 0);
        Self::mask_trailing_bits(clamped, &mut words);
        Self {
            total_chunks: clamped,
            words,
        }
    }

    /// Total number of 16 KiB chunk groups tracked by this bitmap.
    #[must_use]
    pub const fn total_chunks(&self) -> u64 {
        self.total_chunks
    }

    /// Borrow the packed little-endian `u64` bitmask words.
    #[must_use]
    pub fn words(&self) -> &[u64] {
        &self.words
    }

    /// Mark chunk group `chunk_index` available. Returns `false` if out of bounds.
    pub fn set_chunk(&mut self, chunk_index: u64) -> bool {
        if chunk_index >= self.total_chunks {
            return false;
        }
        let word_idx = (chunk_index / 64) as usize;
        let bit_idx = (chunk_index % 64) as u32;
        if let Some(word) = self.words.get_mut(word_idx) {
            *word |= 1u64 << bit_idx;
            true
        } else {
            false
        }
    }

    /// Clear chunk group `chunk_index`. Returns `false` if out of bounds.
    pub fn clear_chunk(&mut self, chunk_index: u64) -> bool {
        if chunk_index >= self.total_chunks {
            return false;
        }
        let word_idx = (chunk_index / 64) as usize;
        let bit_idx = (chunk_index % 64) as u32;
        if let Some(word) = self.words.get_mut(word_idx) {
            *word &= !(1u64 << bit_idx);
            true
        } else {
            false
        }
    }

    /// Return `true` iff chunk group `chunk_index` is marked available.
    #[must_use]
    pub fn has_chunk(&self, chunk_index: u64) -> bool {
        if chunk_index >= self.total_chunks {
            return false;
        }
        let word_idx = (chunk_index / 64) as usize;
        let bit_idx = (chunk_index % 64) as u32;
        self.words.get(word_idx).is_some_and(|word| (word & (1u64 << bit_idx)) != 0)
    }

    /// Return `true` iff every chunk group in `start_chunk..end_chunk` is marked available.
    #[must_use]
    pub fn has_range(&self, start_chunk: u64, end_chunk: u64) -> bool {
        if start_chunk > end_chunk || end_chunk > self.total_chunks {
            return false;
        }
        (start_chunk..end_chunk).all(|idx| self.has_chunk(idx))
    }

    /// Count how many chunk groups are currently marked available.
    #[must_use]
    pub fn available_count(&self) -> u64 {
        self.words.iter().map(|word| u64::from(word.count_ones())).sum()
    }

    /// Return `true` iff all `total_chunks` chunk groups are marked available.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.available_count() == self.total_chunks
    }

    /// Merge availability bits from `other` into `self` (bitwise OR over common range).
    pub fn union_with(&mut self, other: &Self) {
        let shared_words = self.words.len().min(other.words.len());
        for idx in 0..shared_words {
            self.words[idx] |= other.words[idx];
        }
        Self::mask_trailing_bits(self.total_chunks, &mut self.words);
    }

    /// Return the sorted list of chunk-group indices not yet set in this bitmap.
    #[must_use]
    pub fn missing_chunks(&self) -> Vec<u64> {
        (0..self.total_chunks).filter(|&idx| !self.has_chunk(idx)).collect()
    }

    fn word_count_for(total_chunks: u64) -> usize {
        usize::try_from(total_chunks.div_ceil(64)).unwrap_or(0)
    }

    fn mask_trailing_bits(total_chunks: u64, words: &mut [u64]) {
        let rem = (total_chunks % 64) as u32;
        if rem > 0
            && let Some(last) = words.last_mut()
        {
            *last &= (1u64 << rem) - 1;
        }
    }
}

/// Peer endpoint and advertised partial chunk availability for striped swarming.
#[derive(Clone, Debug)]
pub struct SwarmPeerCandidate {
    pub addr: EndpointAddr,
    pub availability: HaveChunkBitmap,
}

impl SwarmPeerCandidate {
    /// Construct a peer candidate advertising a complete blob of `total_bytes` bytes.
    #[must_use]
    pub fn with_full_blob(addr: EndpointAddr, total_bytes: u64) -> Self {
        Self {
            addr,
            availability: HaveChunkBitmap::full_for_blob_bytes(total_bytes),
        }
    }

    /// Construct a peer candidate with an explicit partial [`HaveChunkBitmap`].
    #[must_use]
    pub fn with_bitmap(addr: EndpointAddr, availability: HaveChunkBitmap) -> Self {
        Self { addr, availability }
    }
}

/// Execution configuration for [`striped_swarm_fetch_verified`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StripedSwarmConfig {
    /// Number of 16 KiB Bao chunk groups fetched per disjoint stripe (`>= 1`).
    pub chunk_groups_per_stripe: u64,
    /// Maximum number of concurrent striped QUIC range fetches (`>= 1`).
    pub max_concurrency: usize,
    /// Upper bound / static hedge deadline before racing an alternate peer.
    pub hedge_delay: Duration,
    /// When `true`, tighten the hedge deadline to the live EWMA scoreboard p95 latency
    /// (clamped between [`MIN_ADAPTIVE_HEDGE_DELAY`] and `hedge_delay`).
    pub use_adaptive_p95_hedge: bool,
    /// Per-attempt QUIC transfer timeout for a single stripe fetch.
    pub per_attempt_timeout: Duration,
    /// Maximum retry rounds per stripe before failing closed.
    pub max_stripe_attempts: usize,
}

impl Default for StripedSwarmConfig {
    fn default() -> Self {
        Self {
            chunk_groups_per_stripe: DEFAULT_SWARM_CHUNK_GROUPS_PER_STRIPE,
            max_concurrency: DEFAULT_SWARM_MAX_CONCURRENCY,
            hedge_delay: DEFAULT_SWARM_HEDGE_DELAY,
            use_adaptive_p95_hedge: true,
            per_attempt_timeout: DEFAULT_SWARM_ATTEMPT_TIMEOUT,
            max_stripe_attempts: DEFAULT_SWARM_MAX_STRIPE_ATTEMPTS,
        }
    }
}

impl StripedSwarmConfig {
    /// Override the number of 16 KiB Bao chunk groups per stripe.
    #[must_use]
    pub const fn with_chunk_groups_per_stripe(mut self, chunk_groups_per_stripe: u64) -> Self {
        self.chunk_groups_per_stripe = chunk_groups_per_stripe;
        self
    }

    /// Override maximum concurrent striped QUIC fetches.
    #[must_use]
    pub const fn with_max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.max_concurrency = max_concurrency;
        self
    }

    /// Override the hedge deadline.
    #[must_use]
    pub const fn with_hedge_delay(mut self, hedge_delay: Duration) -> Self {
        self.hedge_delay = hedge_delay;
        self
    }

    /// Toggle adaptive p95 hedge tightening.
    #[must_use]
    pub const fn with_adaptive_p95_hedge(mut self, enabled: bool) -> Self {
        self.use_adaptive_p95_hedge = enabled;
        self
    }

    /// Override the per-attempt QUIC transfer timeout.
    #[must_use]
    pub const fn with_per_attempt_timeout(mut self, timeout: Duration) -> Self {
        self.per_attempt_timeout = timeout;
        self
    }

    /// Override maximum retry rounds per stripe.
    #[must_use]
    pub const fn with_max_stripe_attempts(mut self, max_attempts: usize) -> Self {
        self.max_stripe_attempts = max_attempts;
        self
    }
}

/// Read-only point-in-time health snapshot of one peer in [`SwarmPeerScoreboard`].
#[derive(Clone, Debug, PartialEq)]
pub struct PeerHealthSnapshot {
    pub peer_id: EndpointId,
    pub ewma_latency_ms: f64,
    pub effective_score_ms: Option<f64>,
    pub success_count: u64,
    pub error_count: u64,
    pub timeout_count: u64,
    pub quarantined: bool,
    pub quarantine_reason: Option<String>,
}

#[derive(Clone, Debug)]
struct PeerMetrics {
    ewma_latency_ms: f64,
    has_latency_sample: bool,
    success_count: u64,
    error_count: u64,
    timeout_count: u64,
    quarantined: bool,
    quarantine_reason: Option<String>,
}

/// EWMA latency scorer, error/stall penalizer, p95 hedge estimator, and permanent Byzantine
/// quarantine ledger for swarm peers.
#[derive(Clone, Debug)]
pub struct SwarmPeerScoreboard {
    ewma_alpha: f64,
    initial_latency_ms: f64,
    error_penalty_ms: f64,
    timeout_penalty_ms: f64,
    peers: BTreeMap<EndpointId, PeerMetrics>,
    recent_latencies_ms: VecDeque<u64>,
    byzantine_rejections: u64,
}

impl Default for SwarmPeerScoreboard {
    fn default() -> Self {
        Self::with_policy(
            DEFAULT_EWMA_ALPHA,
            DEFAULT_INITIAL_LATENCY_MS,
            DEFAULT_ERROR_PENALTY_MS,
            DEFAULT_TIMEOUT_PENALTY_MS,
        )
    }
}

impl SwarmPeerScoreboard {
    /// Construct a scoreboard with explicit EWMA alpha, initial prior, and penalty weights.
    #[must_use]
    pub fn with_policy(
        ewma_alpha: f64,
        initial_latency_ms: f64,
        error_penalty_ms: f64,
        timeout_penalty_ms: f64,
    ) -> Self {
        let alpha = if ewma_alpha.is_finite() {
            ewma_alpha.clamp(0.05, 1.0)
        } else {
            DEFAULT_EWMA_ALPHA
        };
        let init_ms = if initial_latency_ms.is_finite() && initial_latency_ms > 0.0 {
            initial_latency_ms
        } else {
            DEFAULT_INITIAL_LATENCY_MS
        };
        let err_pen = if error_penalty_ms.is_finite() && error_penalty_ms >= 0.0 {
            error_penalty_ms
        } else {
            DEFAULT_ERROR_PENALTY_MS
        };
        let to_pen = if timeout_penalty_ms.is_finite() && timeout_penalty_ms >= 0.0 {
            timeout_penalty_ms
        } else {
            DEFAULT_TIMEOUT_PENALTY_MS
        };
        Self {
            ewma_alpha: alpha,
            initial_latency_ms: init_ms,
            error_penalty_ms: err_pen,
            timeout_penalty_ms: to_pen,
            peers: BTreeMap::new(),
            recent_latencies_ms: VecDeque::with_capacity(LATENCY_WINDOW_CAPACITY),
            byzantine_rejections: 0,
        }
    }

    /// Ensure `peer` exists in the scoreboard with neutral initial metrics.
    pub fn register_peer(&mut self, peer: EndpointId) {
        self.peers.entry(peer).or_insert_with(|| PeerMetrics {
            ewma_latency_ms: self.initial_latency_ms,
            has_latency_sample: false,
            success_count: 0,
            error_count: 0,
            timeout_count: 0,
            quarantined: false,
            quarantine_reason: None,
        });
    }

    /// Record a verified chunk-stripe success and update the peer's EWMA latency.
    ///
    /// Never lifts a permanent Byzantine quarantine.
    pub fn record_success(&mut self, peer: EndpointId, latency: Duration) {
        self.register_peer(peer);
        let sample_ms = (latency.as_secs_f64() * 1_000.0).max(MIN_SAMPLE_LATENCY_MS);
        let alpha = self.ewma_alpha;
        if let Some(entry) = self.peers.get_mut(&peer) {
            if entry.quarantined {
                return;
            }
            if entry.has_latency_sample {
                entry.ewma_latency_ms = alpha * sample_ms + (1.0 - alpha) * entry.ewma_latency_ms;
            } else {
                entry.ewma_latency_ms = sample_ms;
                entry.has_latency_sample = true;
            }
            entry.success_count = entry.success_count.saturating_add(1);
        }
        let rounded_ms = sample_ms.ceil().clamp(1.0, u64::MAX as f64) as u64;
        if self.recent_latencies_ms.len() >= LATENCY_WINDOW_CAPACITY {
            self.recent_latencies_ms.pop_front();
        }
        self.recent_latencies_ms.push_back(rounded_ms);
    }

    /// Record a transient transport/protocol error against `peer`.
    pub fn record_error(&mut self, peer: EndpointId) {
        self.register_peer(peer);
        if let Some(entry) = self.peers.get_mut(&peer) {
            entry.error_count = entry.error_count.saturating_add(1);
        }
    }

    /// Record a stall / timeout / hedged loss against `peer`.
    pub fn record_timeout(&mut self, peer: EndpointId) {
        self.register_peer(peer);
        if let Some(entry) = self.peers.get_mut(&peer) {
            entry.timeout_count = entry.timeout_count.saturating_add(1);
        }
    }

    /// Permanently quarantine `peer` for serving a Bao-mismatched / Byzantine chunk.
    pub fn quarantine_byzantine(&mut self, peer: EndpointId, reason: impl Into<String>) {
        self.register_peer(peer);
        self.byzantine_rejections = self.byzantine_rejections.saturating_add(1);
        if let Some(entry) = self.peers.get_mut(&peer) {
            entry.quarantined = true;
            if entry.quarantine_reason.is_none() {
                entry.quarantine_reason = Some(reason.into());
            }
        }
    }

    /// Return `true` iff `peer` has been permanently quarantined for Byzantine behavior.
    #[must_use]
    pub fn is_quarantined(&self, peer: EndpointId) -> bool {
        self.peers.get(&peer).is_some_and(|entry| entry.quarantined)
    }

    /// Total count of Byzantine / Bao-mismatched chunk rejections observed by this scoreboard.
    #[must_use]
    pub const fn byzantine_rejections(&self) -> u64 {
        self.byzantine_rejections
    }

    /// Compute the effective ranking score (lower is better) for `peer`, or `None` if quarantined.
    #[must_use]
    pub fn effective_score_ms(&self, peer: EndpointId) -> Option<f64> {
        let Some(entry) = self.peers.get(&peer) else {
            return Some(self.initial_latency_ms);
        };
        if entry.quarantined {
            return None;
        }
        Some(
            entry.ewma_latency_ms
                + (entry.error_count as f64) * self.error_penalty_ms
                + (entry.timeout_count as f64) * self.timeout_penalty_ms,
        )
    }

    /// Return all non-quarantined peers from `candidates`, deduplicated and sorted ascending
    /// by EWMA latency + error/timeout penalty (with deterministic `EndpointId` tie-breaking).
    #[must_use]
    pub fn ranked_healthy_peers(&self, candidates: &[EndpointId]) -> Vec<EndpointId> {
        let mut unique = BTreeSet::new();
        let mut scored = Vec::with_capacity(candidates.len());
        for &peer in candidates {
            if !unique.insert(peer) {
                continue;
            }
            if let Some(score) = self.effective_score_ms(peer) {
                scored.push((score, peer));
            }
        }
        scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, peer)| peer).collect()
    }

    /// Estimate the live 95th-percentile stripe latency once at least 4 samples are collected.
    #[must_use]
    pub fn p95_latency(&self) -> Option<Duration> {
        if self.recent_latencies_ms.len() < MIN_P95_SAMPLES {
            return None;
        }
        let mut sorted: Vec<u64> = self.recent_latencies_ms.iter().copied().collect();
        sorted.sort_unstable();
        let rank = (sorted.len() * 95).div_ceil(100);
        let idx = rank.saturating_sub(1).min(sorted.len() - 1);
        Some(Duration::from_millis(sorted[idx]))
    }

    /// Compute the effective hedge delay, tightening `configured` with live p95 latency when
    /// sufficient healthy samples have been observed.
    #[must_use]
    pub fn adaptive_hedge_delay(&self, configured: Duration) -> Duration {
        let Some(p95) = self.p95_latency() else {
            return configured;
        };
        let floor = MIN_ADAPTIVE_HEDGE_DELAY.min(configured);
        p95.max(floor).min(configured)
    }

    /// Inspect the current health metrics for `peer`.
    #[must_use]
    pub fn snapshot(&self, peer: EndpointId) -> Option<PeerHealthSnapshot> {
        let entry = self.peers.get(&peer)?;
        Some(PeerHealthSnapshot {
            peer_id: peer,
            ewma_latency_ms: entry.ewma_latency_ms,
            effective_score_ms: self.effective_score_ms(peer),
            success_count: entry.success_count,
            error_count: entry.error_count,
            timeout_count: entry.timeout_count,
            quarantined: entry.quarantined,
            quarantine_reason: entry.quarantine_reason.clone(),
        })
    }

    fn select_stripe_primary(&self, ranked_healthy: &[EndpointId], stripe_index: u64) -> Option<EndpointId> {
        let first = *ranked_healthy.first()?;
        let best_score = self.effective_score_ms(first)?;
        // Stripe concurrently across all healthy peers within 2x of the fastest healthy peer
        // (and across all untried peers during cold start), while demoting penalized peers.
        let threshold = (best_score * 2.0).max(self.initial_latency_ms * 1.5);
        let mut active_pool = Vec::with_capacity(ranked_healthy.len());
        for &peer in ranked_healthy {
            let unpenalized = self.peers.get(&peer).is_none_or(|m| m.error_count == 0 && m.timeout_count == 0);
            let within_band = self.effective_score_ms(peer).is_some_and(|score| score <= threshold);
            if unpenalized && within_band {
                active_pool.push(peer);
            }
        }
        if active_pool.is_empty() {
            return Some(first);
        }
        let slot = (stripe_index as usize) % active_pool.len();
        Some(active_pool[slot])
    }
}

/// Compute the number of 16 KiB Bao chunk groups required to cover `blob_bytes` bytes.
#[must_use]
pub const fn chunk_groups_for_blob_bytes(blob_bytes: u64) -> u64 {
    blob_bytes.div_ceil(SWARM_CHUNK_GROUP_BYTES)
}

#[derive(Clone, Copy, Debug)]
struct StripePlan {
    stripe_index: u64,
    group_start: u64,
    group_end: u64,
    byte_start: u64,
    byte_len: usize,
}

#[derive(Debug)]
struct StripeSuccess {
    stripe: StripePlan,
    bytes: Vec<u8>,
    winner_peer: EndpointId,
    hedged_win: bool,
}

#[derive(Debug)]
struct StripeAttemptOutput {
    peer_id: EndpointId,
    is_hedge: bool,
    result: Result<(Vec<u8>, Duration), AttemptFailure>,
}

#[derive(Debug)]
enum AttemptFailure {
    Byzantine(String),
    Timeout,
    Transient(String),
}

impl AttemptFailure {
    fn describe(&self) -> String {
        match self {
            Self::Byzantine(detail) => format!("byzantine Bao mismatch: {detail}"),
            Self::Timeout => "stripe fetch timed out".to_owned(),
            Self::Transient(detail) => format!("transient fetch error: {detail}"),
        }
    }
}

fn classify_bao_range_error(err: BaoRangeError) -> AttemptFailure {
    match err {
        BaoRangeError::Deadline => AttemptFailure::Timeout,
        BaoRangeError::Transport { detail } | BaoRangeError::ProtocolError { detail } => {
            AttemptFailure::Transient(detail)
        }
        BaoRangeError::BaoVerificationFailed { detail } => {
            let lower = detail.to_ascii_lowercase();
            let looks_like_transport_drop = lower.contains("connection lost")
                || lower.contains("timed out")
                || lower.contains("application closed")
                || lower.contains("locally closed")
                || lower.contains("connection closed");
            if looks_like_transport_drop {
                AttemptFailure::Transient(detail)
            } else {
                AttemptFailure::Byzantine(detail)
            }
        }
        other => AttemptFailure::Transient(other.to_string()),
    }
}

async fn fetch_single_stripe_from_peer(
    endpoint: Endpoint,
    peer_addr: EndpointAddr,
    root_hash: Hash,
    total_bytes: u64,
    stripe: StripePlan,
    attempt_timeout: Duration,
) -> Result<(Vec<u8>, Duration), AttemptFailure> {
    let started = Instant::now();
    let ticket = BlobTicket::new(peer_addr, root_hash, BlobFormat::Raw);
    let result = fetch_bao_verified_byte_range_with_endpoint_timeout(
        &endpoint,
        &ticket,
        stripe.byte_start,
        stripe.byte_len,
        attempt_timeout,
    )
    .await
    .map_err(classify_bao_range_error)?;

    if result.total_blob_bytes != total_bytes {
        return Err(AttemptFailure::Byzantine(format!(
            "announced blob size mismatch: expected {total_bytes}, peer announced {}",
            result.total_blob_bytes
        )));
    }
    if result.bytes.len() != stripe.byte_len {
        return Err(AttemptFailure::Byzantine(format!(
            "verified stripe byte length mismatch at offset {}: expected {}, got {}",
            stripe.byte_start,
            stripe.byte_len,
            result.bytes.len()
        )));
    }
    Ok((result.bytes, started.elapsed()))
}

fn lock_scoreboard(scoreboard: &Mutex<SwarmPeerScoreboard>) -> std::sync::MutexGuard<'_, SwarmPeerScoreboard> {
    match scoreboard.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn record_attempt_failure(scoreboard: &Mutex<SwarmPeerScoreboard>, peer_id: EndpointId, failure: &AttemptFailure) {
    let mut guard = lock_scoreboard(scoreboard);
    match failure {
        AttemptFailure::Byzantine(detail) => {
            guard.quarantine_byzantine(peer_id, detail.clone());
        }
        AttemptFailure::Timeout => {
            guard.record_timeout(peer_id);
        }
        AttemptFailure::Transient(_) => {
            guard.record_error(peer_id);
        }
    }
}

fn eligible_peer_ids_for_stripe(peers: &[SwarmPeerCandidate], stripe: StripePlan) -> Vec<EndpointId> {
    peers
        .iter()
        .filter(|candidate| candidate.availability.has_range(stripe.group_start, stripe.group_end))
        .map(|candidate| candidate.addr.id)
        .collect()
}

fn lookup_peer_addr(peers: &[SwarmPeerCandidate], peer_id: EndpointId) -> Option<EndpointAddr> {
    peers.iter().find(|candidate| candidate.addr.id == peer_id).map(|c| c.addr.clone())
}

async fn execute_hedged_stripe(
    endpoint: Endpoint,
    root_hash: Hash,
    total_bytes: u64,
    stripe: StripePlan,
    peers: Arc<Vec<SwarmPeerCandidate>>,
    scoreboard: Arc<Mutex<SwarmPeerScoreboard>>,
    config: StripedSwarmConfig,
) -> Result<StripeSuccess, StripedSwarmError> {
    let eligible_ids = eligible_peer_ids_for_stripe(&peers, stripe);
    if eligible_ids.is_empty() {
        let rej = lock_scoreboard(&scoreboard).byzantine_rejections();
        return Err(StripedSwarmError::NoHealthyPeers {
            stripe_index: stripe.stripe_index,
            byzantine_rejections: rej,
            detail: format!("no peer bitmap covers chunk groups {}..{}", stripe.group_start, stripe.group_end),
        });
    }

    let mut last_failure = String::from("no peer attempt succeeded");

    for attempt_round in 0..config.max_stripe_attempts {
        let (primary_id, hedge_delay) = {
            let guard = lock_scoreboard(&scoreboard);
            let ranked = guard.ranked_healthy_peers(&eligible_ids);
            let Some(primary) =
                guard.select_stripe_primary(&ranked, stripe.stripe_index.saturating_add(attempt_round as u64))
            else {
                return Err(StripedSwarmError::NoHealthyPeers {
                    stripe_index: stripe.stripe_index,
                    byzantine_rejections: guard.byzantine_rejections(),
                    detail: last_failure,
                });
            };
            let delay = if config.use_adaptive_p95_hedge {
                guard.adaptive_hedge_delay(config.hedge_delay)
            } else {
                config.hedge_delay
            };
            (primary, delay)
        };

        let Some(primary_addr) = lookup_peer_addr(&peers, primary_id) else {
            continue;
        };

        let mut tried_peers = BTreeSet::new();
        tried_peers.insert(primary_id);
        let mut active_peers = BTreeSet::new();
        active_peers.insert(primary_id);

        let mut in_flight: JoinSet<StripeAttemptOutput> = JoinSet::new();
        in_flight.spawn({
            let ep = endpoint.clone();
            let timeout = config.per_attempt_timeout;
            async move {
                let result =
                    fetch_single_stripe_from_peer(ep, primary_addr, root_hash, total_bytes, stripe, timeout).await;
                StripeAttemptOutput {
                    peer_id: primary_id,
                    is_hedge: false,
                    result,
                }
            }
        });

        while !in_flight.is_empty() {
            let next_alt = {
                let guard = lock_scoreboard(&scoreboard);
                guard.ranked_healthy_peers(&eligible_ids).into_iter().find(|peer| !tried_peers.contains(peer))
            };

            let completed = if next_alt.is_some() {
                let mut timer = pin!(sleep(hedge_delay));
                tokio::select! {
                    biased;
                    joined = in_flight.join_next() => joined,
                    () = &mut timer => None,
                }
            } else {
                in_flight.join_next().await
            };

            match completed {
                Some(Ok(StripeAttemptOutput {
                    peer_id,
                    is_hedge,
                    result: Ok((bytes, elapsed)),
                })) => {
                    active_peers.remove(&peer_id);
                    {
                        let mut guard = lock_scoreboard(&scoreboard);
                        guard.record_success(peer_id, elapsed);
                        if is_hedge {
                            for &stalled_peer in &active_peers {
                                guard.record_timeout(stalled_peer);
                            }
                        }
                    }
                    in_flight.abort_all();
                    while in_flight.join_next().await.is_some() {}
                    return Ok(StripeSuccess {
                        stripe,
                        bytes,
                        winner_peer: peer_id,
                        hedged_win: is_hedge,
                    });
                }
                Some(Ok(StripeAttemptOutput {
                    peer_id,
                    result: Err(failure),
                    ..
                })) => {
                    active_peers.remove(&peer_id);
                    last_failure = failure.describe();
                    record_attempt_failure(&scoreboard, peer_id, &failure);
                    if in_flight.is_empty() {
                        // Launch the next untried healthy peer immediately on fast failure.
                        let immediate_alt = {
                            let guard = lock_scoreboard(&scoreboard);
                            guard
                                .ranked_healthy_peers(&eligible_ids)
                                .into_iter()
                                .find(|peer| !tried_peers.contains(peer))
                        };
                        if let Some(alt_id) = immediate_alt
                            && let Some(alt_addr) = lookup_peer_addr(&peers, alt_id)
                        {
                            tried_peers.insert(alt_id);
                            active_peers.insert(alt_id);
                            let ep = endpoint.clone();
                            let timeout = config.per_attempt_timeout;
                            in_flight.spawn(async move {
                                let result = fetch_single_stripe_from_peer(
                                    ep,
                                    alt_addr,
                                    root_hash,
                                    total_bytes,
                                    stripe,
                                    timeout,
                                )
                                .await;
                                StripeAttemptOutput {
                                    peer_id: alt_id,
                                    is_hedge: false,
                                    result,
                                }
                            });
                        }
                    }
                }
                Some(Err(join_err)) => {
                    last_failure = format!("stripe attempt task failed: {join_err}");
                }
                None => {
                    // Hedge deadline elapsed while in-flight peer(s) stalled: race fastest alternate.
                    if let Some(alt_id) = next_alt
                        && let Some(alt_addr) = lookup_peer_addr(&peers, alt_id)
                    {
                        tried_peers.insert(alt_id);
                        active_peers.insert(alt_id);
                        let ep = endpoint.clone();
                        let timeout = config.per_attempt_timeout;
                        in_flight.spawn(async move {
                            let result =
                                fetch_single_stripe_from_peer(ep, alt_addr, root_hash, total_bytes, stripe, timeout)
                                    .await;
                            StripeAttemptOutput {
                                peer_id: alt_id,
                                is_hedge: true,
                                result,
                            }
                        });
                    }
                }
            }
        }
    }

    let rej = lock_scoreboard(&scoreboard).byzantine_rejections();
    Err(StripedSwarmError::NoHealthyPeers {
        stripe_index: stripe.stripe_index,
        byzantine_rejections: rej,
        detail: last_failure,
    })
}

/// Fetch and cryptographically Bao-verify a blob by striping disjoint 16 KiB-aligned Bao chunk
/// ranges across healthy peers concurrently, racing hedged tail-chunk copies past the hedge
/// deadline, permanently quarantining Byzantine peers, and sealing the verified bytes into a
/// linear [`VerifiedSwarmAssembly`] witness.
pub async fn striped_swarm_fetch_verified(
    endpoint: &Endpoint,
    root_digest: Blake3Hex,
    total_bytes: u64,
    peers: &[SwarmPeerCandidate],
    scoreboard: &mut SwarmPeerScoreboard,
    config: &StripedSwarmConfig,
) -> Result<VerifiedSwarmAssembly, StripedSwarmError> {
    if config.chunk_groups_per_stripe == 0 {
        return Err(StripedSwarmError::InvalidConfig {
            detail: "chunk_groups_per_stripe must be >= 1".to_owned(),
        });
    }
    if config.max_concurrency == 0 {
        return Err(StripedSwarmError::InvalidConfig {
            detail: "max_concurrency must be >= 1".to_owned(),
        });
    }
    if config.max_stripe_attempts == 0 {
        return Err(StripedSwarmError::InvalidConfig {
            detail: "max_stripe_attempts must be >= 1".to_owned(),
        });
    }
    if total_bytes > MAX_SWARM_BLOB_BYTES {
        return Err(StripedSwarmError::BlobTooLarge {
            requested: total_bytes,
            max: MAX_SWARM_BLOB_BYTES,
        });
    }

    let root_bytes = parse_blake3_hex(root_digest.as_str()).ok_or_else(|| StripedSwarmError::InvalidConfig {
        detail: "root_digest is not canonical 64-char lowercase hex".to_owned(),
    })?;
    let root_hash = Hash::from_bytes(root_bytes);

    // Empty blob fast path: still strictly checks root equality against BLAKE3("").
    if total_bytes == 0 {
        let actual_root = Blake3Hex::from_bytes(blake3::hash(&[]).as_bytes());
        if actual_root != root_digest {
            return Err(StripedSwarmError::RootDigestMismatch {
                expected: root_digest,
                actual: actual_root,
            });
        }
        return Ok(VerifiedSwarmAssembly {
            root_digest,
            total_bytes: 0,
            assembled_bytes: Vec::new(),
            chunks_verified: 0,
            peers_used: 0,
            hedged_wins: 0,
            byzantine_rejections: 0,
        });
    }

    if peers.is_empty() {
        return Err(StripedSwarmError::NoPeersAvailable);
    }

    for candidate in peers {
        scoreboard.register_peer(candidate.addr.id);
    }

    let total_groups = chunk_groups_for_blob_bytes(total_bytes);
    let mut stripes = Vec::new();
    let mut group_start = 0u64;
    let mut stripe_index = 0u64;
    while group_start < total_groups {
        let group_end = group_start.saturating_add(config.chunk_groups_per_stripe).min(total_groups);
        let byte_start = group_start.saturating_mul(SWARM_CHUNK_GROUP_BYTES);
        let byte_end = group_end.saturating_mul(SWARM_CHUNK_GROUP_BYTES).min(total_bytes);
        let byte_len =
            usize::try_from(byte_end.saturating_sub(byte_start)).map_err(|_| StripedSwarmError::BlobTooLarge {
                requested: total_bytes,
                max: MAX_SWARM_BLOB_BYTES,
            })?;
        stripes.push(StripePlan {
            stripe_index,
            group_start,
            group_end,
            byte_start,
            byte_len,
        });
        group_start = group_end;
        stripe_index = stripe_index.saturating_add(1);
    }

    let initial_byzantine = scoreboard.byzantine_rejections();
    let shared_scoreboard = Arc::new(Mutex::new(scoreboard.clone()));
    let shared_peers = Arc::new(peers.to_vec());

    let total_len_usize = usize::try_from(total_bytes).map_err(|_| StripedSwarmError::BlobTooLarge {
        requested: total_bytes,
        max: MAX_SWARM_BLOB_BYTES,
    })?;
    let mut assembled_bytes = vec![0u8; total_len_usize];
    let expected_stripes = stripes.len() as u64;
    let mut verified_flags = vec![false; stripes.len()];
    let mut chunks_verified = 0u64;
    let mut hedged_wins = 0u64;
    let mut winners = BTreeSet::new();

    let mut pending = stripes.into_iter();
    let mut join_set = JoinSet::new();
    let concurrency = config.max_concurrency.min(expected_stripes as usize).max(1);

    for _ in 0..concurrency {
        if let Some(stripe) = pending.next() {
            join_set.spawn(execute_hedged_stripe(
                endpoint.clone(),
                root_hash,
                total_bytes,
                stripe,
                Arc::clone(&shared_peers),
                Arc::clone(&shared_scoreboard),
                config.clone(),
            ));
        }
    }

    let mut first_error: Option<StripedSwarmError> = None;

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(success)) => {
                let idx = success.stripe.stripe_index as usize;
                let dst_start = success.stripe.byte_start as usize;
                let dst_end = dst_start + success.stripe.byte_len;
                if dst_end > assembled_bytes.len() || success.bytes.len() != success.stripe.byte_len {
                    first_error = Some(StripedSwarmError::IncompleteAssembly {
                        verified_stripes: verified_flags.iter().filter(|&&v| v).count() as u64,
                        expected_stripes,
                    });
                    join_set.abort_all();
                    break;
                }
                assembled_bytes[dst_start..dst_end].copy_from_slice(&success.bytes);
                if let Some(slot) = verified_flags.get_mut(idx)
                    && !*slot
                {
                    *slot = true;
                    chunks_verified = chunks_verified
                        .saturating_add(success.stripe.group_end.saturating_sub(success.stripe.group_start));
                }
                winners.insert(success.winner_peer);
                if success.hedged_win {
                    hedged_wins = hedged_wins.saturating_add(1);
                }

                if let Some(next_stripe) = pending.next() {
                    join_set.spawn(execute_hedged_stripe(
                        endpoint.clone(),
                        root_hash,
                        total_bytes,
                        next_stripe,
                        Arc::clone(&shared_peers),
                        Arc::clone(&shared_scoreboard),
                        config.clone(),
                    ));
                }
            }
            Ok(Err(err)) => {
                first_error = Some(err);
                join_set.abort_all();
                break;
            }
            Err(join_err) => {
                first_error = Some(StripedSwarmError::WorkerPanicked {
                    detail: join_err.to_string(),
                });
                join_set.abort_all();
                break;
            }
        }
    }

    // Drain any aborted tasks cleanly before updating caller's scoreboard.
    while join_set.join_next().await.is_some() {}

    *scoreboard = lock_scoreboard(&shared_scoreboard).clone();
    let byzantine_rejections = scoreboard.byzantine_rejections().saturating_sub(initial_byzantine);

    if let Some(err) = first_error {
        return Err(err);
    }

    let verified_stripes = verified_flags.iter().filter(|&&v| v).count() as u64;
    if verified_stripes != expected_stripes || assembled_bytes.len() as u64 != total_bytes {
        return Err(StripedSwarmError::IncompleteAssembly {
            verified_stripes,
            expected_stripes,
        });
    }

    // Final full-blob BLAKE3 root equality verification before sealing the linear witness.
    let actual_root = Blake3Hex::from_bytes(blake3::hash(&assembled_bytes).as_bytes());
    if actual_root != root_digest {
        return Err(StripedSwarmError::RootDigestMismatch {
            expected: root_digest,
            actual: actual_root,
        });
    }

    Ok(VerifiedSwarmAssembly {
        root_digest,
        total_bytes,
        assembled_bytes,
        chunks_verified,
        peers_used: winners.len(),
        hedged_wins,
        byzantine_rejections,
    })
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::net::SocketAddr;
    use std::net::SocketAddrV4;

    use iroh::RelayMode;
    use iroh::SecretKey;
    use iroh::endpoint::Connection;
    use iroh::endpoint::presets;
    use iroh::protocol::AcceptError;
    use iroh::protocol::ProtocolHandler;
    use iroh::protocol::Router;
    use iroh_blobs::BlobsProtocol;
    use iroh_blobs::api::TempTag;
    use iroh_blobs::provider::events::EventSender;
    use iroh_blobs::store::mem::MemStore;

    use super::*;
    use crate::bao_range_stream::bind_range_client_endpoint;
    use crate::shutdown_mesh_components;
    use crate::store_mesh::high_throughput_transport_config;
    use crate::store_mesh::wait_for_endpoint_addrs;

    fn deterministic_payload(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i.wrapping_mul(37) ^ (i >> 7) ^ 0xa5) & 0xff) as u8).collect()
    }

    struct LiveTestPeer {
        addr: EndpointAddr,
        endpoint: Endpoint,
        router: Router,
        store: MemStore,
        _tag: TempTag,
    }

    impl LiveTestPeer {
        async fn shutdown(self) {
            shutdown_mesh_components(self.router, self.store, self.endpoint).await;
        }
    }

    async fn bind_loopback_server_endpoint() -> Endpoint {
        let loopback = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .transport_config(high_throughput_transport_config())
            .bind_addr(loopback)
            .expect("bind loopback addr")
            .bind()
            .await
            .expect("bind loopback endpoint");
        let _ = wait_for_endpoint_addrs(&endpoint).await;
        endpoint
    }

    async fn spawn_honest_peer(payload: &[u8]) -> LiveTestPeer {
        let endpoint = bind_loopback_server_endpoint().await;
        let addr = endpoint.addr();
        let store = MemStore::new();
        let tag = store.blobs().add_bytes(payload.to_vec()).temp_tag().await.expect("import honest blob");
        let protocol = BlobsProtocol::new(&store, None);
        let router = Router::builder(endpoint.clone()).accept(iroh_blobs::ALPN, protocol).spawn();
        LiveTestPeer {
            addr,
            endpoint,
            router,
            store,
            _tag: tag,
        }
    }

    #[derive(Clone, Debug)]
    struct SlowStalledBlobsProtocol {
        store: iroh_blobs::api::Store,
        stall_delay: Duration,
    }

    impl ProtocolHandler for SlowStalledBlobsProtocol {
        async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
            sleep(self.stall_delay).await;
            iroh_blobs::provider::handle_connection(conn, self.store.clone(), EventSender::DEFAULT).await;
            Ok(())
        }
    }

    async fn spawn_slow_stalled_peer(payload: &[u8], stall_delay: Duration) -> LiveTestPeer {
        let endpoint = bind_loopback_server_endpoint().await;
        let addr = endpoint.addr();
        let store = MemStore::new();
        let tag = store.blobs().add_bytes(payload.to_vec()).temp_tag().await.expect("import slow peer blob");
        let protocol = SlowStalledBlobsProtocol {
            store: store.clone().into(),
            stall_delay,
        };
        let router = Router::builder(endpoint.clone()).accept(iroh_blobs::ALPN, protocol).spawn();
        LiveTestPeer {
            addr,
            endpoint,
            router,
            store,
            _tag: tag,
        }
    }

    /// Byzantine QUIC server that fetches the genuine Bao range response from an honest
    /// backing peer and flips 1 single bit inside the leaf payload before sending it back.
    #[derive(Clone, Debug)]
    struct ByzantineBitFlipBlobsProtocol {
        proxy_endpoint: Endpoint,
        honest_backing_addr: EndpointAddr,
    }

    impl ProtocolHandler for ByzantineBitFlipBlobsProtocol {
        async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
            while let Ok((mut client_send, mut client_recv)) = conn.accept_bi().await {
                let Ok(req_bytes) = client_recv.read_to_end(64 * 1024).await else {
                    break;
                };
                let Ok(upstream_conn) =
                    self.proxy_endpoint.connect(self.honest_backing_addr.clone(), iroh_blobs::ALPN).await
                else {
                    break;
                };
                let Ok((mut up_send, mut up_recv)) = upstream_conn.open_bi().await else {
                    break;
                };
                if up_send.write_all(&req_bytes).await.is_err() || up_send.finish().is_err() {
                    break;
                }
                let Ok(mut genuine_bao_stream) = up_recv.read_to_end(2 * 1024 * 1024).await else {
                    break;
                };
                // Flip exactly 1 bit in the leaf payload region (past the 8-byte LE size prefix).
                if genuine_bao_stream.len() > 8 {
                    let flip_idx = genuine_bao_stream.len() - 1;
                    genuine_bao_stream[flip_idx] ^= 0x01;
                }
                let _ = client_send.write_all(&genuine_bao_stream).await;
                let _ = client_send.finish();
                let _ = client_send.stopped().await;
            }
            Ok(())
        }
    }

    struct LiveByzantinePeer {
        addr: EndpointAddr,
        endpoint: Endpoint,
        proxy_endpoint: Endpoint,
        router: Router,
    }

    impl LiveByzantinePeer {
        async fn shutdown(self) {
            let _ = self.router.shutdown().await;
            self.proxy_endpoint.close().await;
            self.endpoint.close().await;
        }
    }

    async fn spawn_byzantine_bitflip_peer(honest_backing_addr: EndpointAddr) -> LiveByzantinePeer {
        let endpoint = bind_loopback_server_endpoint().await;
        let proxy_endpoint = bind_range_client_endpoint(false, true).await.expect("bind byzantine proxy endpoint");
        let addr = endpoint.addr();
        let protocol = ByzantineBitFlipBlobsProtocol {
            proxy_endpoint: proxy_endpoint.clone(),
            honest_backing_addr,
        };
        let router = Router::builder(endpoint.clone()).accept(iroh_blobs::ALPN, protocol).spawn();
        LiveByzantinePeer {
            addr,
            endpoint,
            proxy_endpoint,
            router,
        }
    }

    #[test]
    fn have_chunk_bitmap_tracks_partial_ranges_and_masks_trailing_bits() {
        let mut bm = HaveChunkBitmap::empty(70);
        assert_eq!(bm.total_chunks(), 70);
        assert_eq!(bm.words().len(), 2);
        assert_eq!(bm.available_count(), 0);
        assert!(!bm.is_complete());

        assert!(bm.set_chunk(0));
        assert!(bm.set_chunk(1));
        assert!(bm.set_chunk(69));
        assert!(!bm.set_chunk(70));
        assert!(bm.has_chunk(0));
        assert!(bm.has_chunk(69));
        assert!(!bm.has_chunk(70));
        assert!(bm.has_range(0, 2));
        assert!(!bm.has_range(0, 3));
        assert_eq!(bm.available_count(), 3);

        assert!(bm.clear_chunk(1));
        assert!(!bm.has_range(0, 2));

        let full = HaveChunkBitmap::full(70);
        assert_eq!(full.available_count(), 70);
        assert!(full.is_complete());
        assert!(full.has_range(0, 70));
        assert!(!full.has_range(0, 71));
        // Unused bits above 70 (bits 6..64 of word 1) must be zero.
        assert_eq!(full.words()[1], (1u64 << 6) - 1);

        let from_dirty = HaveChunkBitmap::from_words(70, vec![u64::MAX, u64::MAX]);
        assert_eq!(from_dirty, full);

        bm.union_with(&full);
        assert!(bm.is_complete());
        assert!(bm.missing_chunks().is_empty());
    }

    #[test]
    fn scoreboard_ewma_ranking_p95_and_permanent_byzantine_quarantine() {
        let fast = SecretKey::generate().public();
        let slow = SecretKey::generate().public();
        let byz = SecretKey::generate().public();

        let mut sb = SwarmPeerScoreboard::default();
        sb.register_peer(fast);
        sb.register_peer(slow);
        sb.register_peer(byz);

        for ms in [4, 5, 6, 8, 10] {
            sb.record_success(fast, Duration::from_millis(ms));
        }
        sb.record_success(slow, Duration::from_millis(90));
        sb.record_timeout(slow);

        // Byzantine quarantine is permanent and cannot be lifted by later successes.
        sb.quarantine_byzantine(byz, "leaf hash mismatch at chunk 16");
        sb.record_success(byz, Duration::from_millis(1));
        assert!(sb.is_quarantined(byz));
        assert_eq!(sb.byzantine_rejections(), 1);
        assert_eq!(sb.effective_score_ms(byz), None);

        let ranked = sb.ranked_healthy_peers(&[byz, slow, fast]);
        assert_eq!(ranked, vec![fast, slow]);

        let p95 = sb.p95_latency().expect("p95 available with >=4 samples");
        assert!(p95 >= Duration::from_millis(10));
        let adaptive = sb.adaptive_hedge_delay(Duration::from_millis(50));
        assert!(adaptive <= Duration::from_millis(50));
        assert!(adaptive >= MIN_ADAPTIVE_HEDGE_DELAY);

        let byz_snap = sb.snapshot(byz).expect("byz snapshot");
        assert!(byz_snap.quarantined);
        assert_eq!(byz_snap.quarantine_reason.as_deref(), Some("leaf hash mismatch at chunk 16"));
    }

    #[tokio::test]
    async fn empty_blob_seals_on_matching_root_and_rejects_mismatch() {
        let endpoint = bind_range_client_endpoint(false, true).await.expect("bind client endpoint");
        let empty_root = Blake3Hex::from_bytes(blake3::hash(&[]).as_bytes());
        let mut sb = SwarmPeerScoreboard::default();
        let cfg = StripedSwarmConfig::default();

        let witness = striped_swarm_fetch_verified(&endpoint, empty_root.clone(), 0, &[], &mut sb, &cfg)
            .await
            .expect("empty blob seals");
        assert_eq!(witness.root_digest(), &empty_root);
        assert_eq!(witness.total_bytes(), 0);
        assert!(witness.assembled_bytes().is_empty());
        assert_eq!(witness.chunks_verified(), 0);

        let wrong_root = Blake3Hex::from_bytes(&[0xab; 32]);
        let err = striped_swarm_fetch_verified(&endpoint, wrong_root, 0, &[], &mut sb, &cfg)
            .await
            .expect_err("wrong empty root must fail closed");
        assert!(matches!(err, StripedSwarmError::RootDigestMismatch { .. }));

        endpoint.close().await;
    }

    #[tokio::test]
    async fn live_three_peer_iroh_quic_striped_swarm_hedged_racing_and_byzantine_quarantine() {
        // 192 KiB = 12 disjoint 16 KiB Bao chunk groups.
        let payload = deterministic_payload(192 * 1024);
        let root_digest = Blake3Hex::from_bytes(blake3::hash(&payload).as_bytes());

        // Spin up 3 live Iroh 1.5.0 QUIC loopback peers:
        // 1. Fast honest peer
        // 2. Slow/stalled peer (stalls 3s per connection -> triggers hedged racing!)
        // 3. Byzantine peer (serves genuine Bao framing with 1 flipped bit in leaf data!)
        let fast_peer = spawn_honest_peer(&payload).await;
        let slow_peer = spawn_slow_stalled_peer(&payload, Duration::from_secs(3)).await;
        let byzantine_peer = spawn_byzantine_bitflip_peer(fast_peer.addr.clone()).await;

        let client_endpoint = bind_range_client_endpoint(false, true).await.expect("bind client endpoint");

        let candidates = vec![
            SwarmPeerCandidate::with_full_blob(fast_peer.addr.clone(), payload.len() as u64),
            SwarmPeerCandidate::with_full_blob(slow_peer.addr.clone(), payload.len() as u64),
            SwarmPeerCandidate::with_full_blob(byzantine_peer.addr.clone(), payload.len() as u64),
        ];

        let mut scoreboard = SwarmPeerScoreboard::default();
        let config = StripedSwarmConfig::default()
            .with_chunk_groups_per_stripe(1)
            .with_max_concurrency(6)
            .with_hedge_delay(Duration::from_millis(60))
            .with_per_attempt_timeout(Duration::from_secs(5));

        let started = Instant::now();
        let assembly = striped_swarm_fetch_verified(
            &client_endpoint,
            root_digest.clone(),
            payload.len() as u64,
            &candidates,
            &mut scoreboard,
            &config,
        )
        .await
        .expect("striped swarm fetch must complete via hedged racing and Byzantine rejection");
        let elapsed = started.elapsed();

        assert_eq!(assembly.root_digest(), &root_digest);
        assert_eq!(assembly.total_bytes(), payload.len() as u64);
        assert_eq!(assembly.chunks_verified(), 12);
        assert_eq!(assembly.assembled_bytes(), payload.as_slice());
        assert!(
            assembly.byzantine_rejections() >= 1,
            "expected >= 1 Byzantine rejection, got {}",
            assembly.byzantine_rejections()
        );
        assert!(
            assembly.hedged_wins() >= 1,
            "expected >= 1 hedged race win beating stalled peer, got {}",
            assembly.hedged_wins()
        );
        assert!(
            elapsed < Duration::from_millis(2500),
            "hedged racing should beat the 3s stalled peer, took {elapsed:?}"
        );

        // Byzantine peer must be permanently quarantined; fast honest peer remains healthy.
        assert!(scoreboard.is_quarantined(byzantine_peer.addr.id));
        assert!(!scoreboard.is_quarantined(fast_peer.addr.id));
        let fast_snap = scoreboard.snapshot(fast_peer.addr.id).expect("fast peer metrics present");
        assert!(fast_snap.success_count >= 1);

        let slow_snap = scoreboard.snapshot(slow_peer.addr.id).expect("slow peer metrics present");
        assert!(slow_snap.timeout_count >= 1);

        eprintln!(
            "[striped_swarm e2e] bytes={} chunks_verified={} peers_used={} hedged_wins={} byzantine_rejections={} fast_ewma_ms={:.2} elapsed_ms={}",
            assembly.total_bytes(),
            assembly.chunks_verified(),
            assembly.peers_used(),
            assembly.hedged_wins(),
            assembly.byzantine_rejections(),
            fast_snap.ewma_latency_ms,
            elapsed.as_millis()
        );

        let verified_bytes = assembly.into_assembled_bytes();
        assert_eq!(verified_bytes, payload);

        client_endpoint.close().await;
        byzantine_peer.shutdown().await;
        slow_peer.shutdown().await;
        fast_peer.shutdown().await;
    }

    #[tokio::test]
    async fn live_partial_bitmap_disjoint_striping_across_two_honest_peers() {
        // 128 KiB = 8 disjoint 16 KiB Bao chunk groups:
        // Peer A advertises only even chunk groups (0, 2, 4, 6);
        // Peer B advertises only odd chunk groups (1, 3, 5, 7).
        let payload = deterministic_payload(128 * 1024);
        let root_digest = Blake3Hex::from_bytes(blake3::hash(&payload).as_bytes());

        let peer_a = spawn_honest_peer(&payload).await;
        let peer_b = spawn_honest_peer(&payload).await;

        let mut even_bm = HaveChunkBitmap::empty(8);
        let mut odd_bm = HaveChunkBitmap::empty(8);
        for chunk in 0..8u64 {
            if chunk % 2 == 0 {
                even_bm.set_chunk(chunk);
            } else {
                odd_bm.set_chunk(chunk);
            }
        }

        let candidates = vec![
            SwarmPeerCandidate::with_bitmap(peer_a.addr.clone(), even_bm),
            SwarmPeerCandidate::with_bitmap(peer_b.addr.clone(), odd_bm),
        ];

        let client_endpoint = bind_range_client_endpoint(false, true).await.expect("bind client endpoint");
        let mut scoreboard = SwarmPeerScoreboard::default();
        let config = StripedSwarmConfig::default().with_chunk_groups_per_stripe(1).with_max_concurrency(4);

        let assembly = striped_swarm_fetch_verified(
            &client_endpoint,
            root_digest.clone(),
            payload.len() as u64,
            &candidates,
            &mut scoreboard,
            &config,
        )
        .await
        .expect("partial bitmap striping must succeed across both peers");

        assert_eq!(assembly.root_digest(), &root_digest);
        assert_eq!(assembly.chunks_verified(), 8);
        assert_eq!(assembly.peers_used(), 2);
        assert_eq!(assembly.byzantine_rejections(), 0);
        assert_eq!(assembly.assembled_bytes(), payload.as_slice());

        client_endpoint.close().await;
        peer_b.shutdown().await;
        peer_a.shutdown().await;
    }

    #[tokio::test]
    async fn all_byzantine_peers_fail_closed_and_quarantine() {
        let payload = deterministic_payload(32 * 1024);
        let root_digest = Blake3Hex::from_bytes(blake3::hash(&payload).as_bytes());

        let backing = spawn_honest_peer(&payload).await;
        let byz = spawn_byzantine_bitflip_peer(backing.addr.clone()).await;

        let candidates = vec![SwarmPeerCandidate::with_full_blob(
            byz.addr.clone(),
            payload.len() as u64,
        )];
        let client_endpoint = bind_range_client_endpoint(false, true).await.expect("bind client endpoint");
        let mut scoreboard = SwarmPeerScoreboard::default();
        let config = StripedSwarmConfig::default().with_chunk_groups_per_stripe(1).with_max_concurrency(2);

        let err = striped_swarm_fetch_verified(
            &client_endpoint,
            root_digest,
            payload.len() as u64,
            &candidates,
            &mut scoreboard,
            &config,
        )
        .await
        .expect_err("all-Byzantine swarm must fail closed");

        assert!(matches!(err, StripedSwarmError::NoHealthyPeers { .. }));
        assert!(scoreboard.is_quarantined(byz.addr.id));
        assert!(scoreboard.byzantine_rejections() >= 1);

        client_endpoint.close().await;
        byz.shutdown().await;
        backing.shutdown().await;
    }
}
