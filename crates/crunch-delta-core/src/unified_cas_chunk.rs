#![forbid(unsafe_code)]

//! Unified FastCDC + Bao Content-Addressed Storage (CAS) chunk graph,
//! minimal Iroh QUIC delta transfer planner, fail-closed blob reconstructor,
//! and O(1) CoW promotion decision contract.
//!
//! Pure `#![no_std]` + `alloc`: zero filesystem, network, process, clock, or
//! host-OS dependencies.
//!
//! # Unforgeability Invariants (`VerifiedUnifiedChunkGraph`)
//!
//! [`VerifiedUnifiedChunkGraph`] is a linear, non-forgeable cryptographic
//! witness that can only be minted by [`build_and_verify_unified_chunk_graph`]
//! (or [`build_and_verify_unified_chunk_graph_with_config`]) or
//! [`verify_chunk_graph_from_chunks`], which recompute every per-chunk BLAKE3
//! digest and the contiguous whole-file BLAKE3 root digest fail-closed.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use crate::fastcdc::BASIS_POINTS_SCALE;
use crate::fastcdc::FastCdcConfig;
use crate::fastcdc::FastCdcConfigError;
use crate::fastcdc::chunk_bytes_fastcdc;
use crate::quic_mesh_sync::BAO_VERIFICATION_GROUP_BYTES;

/// Default FastCDC profile for unified FastCDC + Bao CAS chunk graphs.
///
/// Uses 16 KiB average chunks (`4 KiB` min, `16 KiB` avg, `64 KiB` max),
/// matching the canonical 16 KiB Bao Merkle verification group size
/// ([`BAO_VERIFICATION_GROUP_BYTES`]).
pub const UNIFIED_CAS_FASTCDC_CONFIG: FastCdcConfig = FastCdcConfig::DEFAULT_16K;

const BAO_GROUP_U32: u32 = 16_384;
const _: () = assert!(BAO_GROUP_U32 as u64 == BAO_VERIFICATION_GROUP_BYTES);

/// Content-addressed FastCDC + Bao chunk span within a verified whole-file
/// chunk graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UnifiedChunkSpan {
    /// Zero-based sequential chunk index inside the parent blob.
    pub chunk_index: u32,
    /// Contiguous starting byte offset inside the parent blob.
    pub offset: u64,
    /// Exact byte length of this chunk (`> 0`).
    pub len: u32,
    /// Number of 16 KiB Bao Merkle verification groups covering this chunk.
    pub bao_group_count: u16,
    /// Exact BLAKE3-256 / Bao root digest of this chunk's bytes.
    pub blake3_digest: [u8; 32],
    /// `true` when this digest already appeared at an earlier `chunk_index` in
    /// the same blob (intra-blob deduplication alias).
    pub is_dedup_alias: bool,
}

impl UnifiedChunkSpan {
    /// Exclusive ending byte offset `offset + len`, or `None` on overflow.
    pub const fn end_offset(self) -> Option<u64> {
        self.offset.checked_add(self.len as u64)
    }

    /// Computes the exact number of 16 KiB Bao verification groups covering a
    /// chunk of `len_bytes` bytes (`0` for an empty slice).
    pub fn expected_bao_groups(len_bytes: u32) -> Option<u16> {
        if len_bytes == 0 {
            return Some(0);
        }
        u16::try_from(len_bytes.div_ceil(BAO_GROUP_U32)).ok()
    }
}

/// Fail-closed verification errors for unified FastCDC + Bao chunk graphs,
/// delta reconstruction, and O(1) CoW promotion planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnifiedCasChunkError {
    InvalidFastCdcConfig(FastCdcConfigError),
    EmptyChunkSpan {
        chunk_index: usize,
    },
    ChunkCountOverflow {
        chunk_index: usize,
    },
    ChunkIndexMismatch {
        expected: u32,
        actual: u32,
    },
    NonContiguousOffset {
        chunk_index: usize,
        expected_offset: u64,
        actual_offset: u64,
    },
    OffsetOverflow {
        chunk_index: usize,
    },
    BaoGroupCountMismatch {
        chunk_index: usize,
        expected: u16,
        actual: u16,
    },
    DedupAliasFlagMismatch {
        chunk_index: usize,
        expected: bool,
        actual: bool,
    },
    MissingChunk {
        chunk_index: usize,
        blake3_digest: [u8; 32],
    },
    ChunkLengthMismatch {
        chunk_index: usize,
        expected_len: u32,
        actual_len: usize,
    },
    ChunkDigestMismatch {
        chunk_index: usize,
        expected: [u8; 32],
        actual: [u8; 32],
    },
    WholeFileRootMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    TotalBytesMismatch {
        expected: u64,
        actual: u64,
    },
    UniqueChunkCountMismatch {
        expected: usize,
        actual: usize,
    },
}

impl From<FastCdcConfigError> for UnifiedCasChunkError {
    fn from(error: FastCdcConfigError) -> Self {
        Self::InvalidFastCdcConfig(error)
    }
}

impl fmt::Display for UnifiedCasChunkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFastCdcConfig(err) => write!(f, "invalid FastCDC config: {err}"),
            Self::EmptyChunkSpan { chunk_index } => {
                write!(f, "unified CAS chunk {chunk_index} has zero length")
            }
            Self::ChunkCountOverflow { chunk_index } => {
                write!(f, "unified CAS chunk index {chunk_index} overflows u32")
            }
            Self::ChunkIndexMismatch { expected, actual } => {
                write!(f, "unified CAS chunk index mismatch: expected {expected}, got {actual}")
            }
            Self::NonContiguousOffset {
                chunk_index,
                expected_offset,
                actual_offset,
            } => write!(
                f,
                "unified CAS chunk {chunk_index} offset mismatch: expected {expected_offset}, got {actual_offset}"
            ),
            Self::OffsetOverflow { chunk_index } => {
                write!(f, "unified CAS chunk {chunk_index} end offset overflowed u64")
            }
            Self::BaoGroupCountMismatch {
                chunk_index,
                expected,
                actual,
            } => {
                write!(f, "unified CAS chunk {chunk_index} Bao group count mismatch: expected {expected}, got {actual}")
            }
            Self::DedupAliasFlagMismatch {
                chunk_index,
                expected,
                actual,
            } => write!(
                f,
                "unified CAS chunk {chunk_index} dedup alias flag mismatch: expected {expected}, got {actual}"
            ),
            Self::MissingChunk { chunk_index, .. } => {
                write!(f, "unified CAS chunk {chunk_index} missing from both local and fetched sets")
            }
            Self::ChunkLengthMismatch {
                chunk_index,
                expected_len,
                actual_len,
            } => {
                write!(f, "unified CAS chunk {chunk_index} length mismatch: expected {expected_len}, got {actual_len}")
            }
            Self::ChunkDigestMismatch { chunk_index, .. } => {
                write!(f, "unified CAS chunk {chunk_index} failed BLAKE3 digest verification")
            }
            Self::WholeFileRootMismatch { .. } => {
                write!(f, "unified CAS graph failed contiguous whole-file BLAKE3 root verification")
            }
            Self::TotalBytesMismatch { expected, actual } => {
                write!(f, "unified CAS total byte length mismatch: expected {expected}, got {actual}")
            }
            Self::UniqueChunkCountMismatch { expected, actual } => {
                write!(f, "unified CAS unique chunk count mismatch: expected {expected}, got {actual}")
            }
        }
    }
}

impl Error for UnifiedCasChunkError {}

/// Linear, non-forgeable cryptographic witness attesting that a complete
/// FastCDC + Bao chunk graph was deterministically partitioned and verified:
/// every chunk BLAKE3 digest, Bao group count, contiguous span layout, and the
/// exact contiguous whole-file BLAKE3 root digest have been recomputed and
/// validated fail-closed.
///
/// # Security Invariants
/// - Strictly private fields: external crates cannot forge via struct literal.
/// - No `pub fn new`, no `Default`, no `Deserialize` (zero `serde` dependency).
/// - Linear resource (no `Clone`, no `Copy`): cannot be duplicated once minted.
///
/// 1. Direct struct-literal forgery is rejected (private fields):
/// ```compile_fail
/// use crunch_delta_core::unified_cas_chunk::VerifiedUnifiedChunkGraph;
///
/// let _forged = VerifiedUnifiedChunkGraph {
///     whole_file_root: [0u8; 32],
///     total_bytes: 0,
///     chunks: Vec::new(),
///     dedup_unique_chunks: 0,
/// };
/// ```
///
/// 2. No forgeable `pub fn new` constructor exists:
/// ```compile_fail
/// use crunch_delta_core::unified_cas_chunk::VerifiedUnifiedChunkGraph;
///
/// let _forged = VerifiedUnifiedChunkGraph::new([0u8; 32], 0, Vec::new(), 0);
/// ```
///
/// 3. Linear ownership: `Clone` is not implemented:
/// ```compile_fail
/// use crunch_delta_core::unified_cas_chunk::VerifiedUnifiedChunkGraph;
///
/// fn require_clone<T: Clone>() {}
/// require_clone::<VerifiedUnifiedChunkGraph>();
/// ```
///
/// 4. `Default` construction is rejected:
/// ```compile_fail
/// use crunch_delta_core::unified_cas_chunk::VerifiedUnifiedChunkGraph;
///
/// let _forged: VerifiedUnifiedChunkGraph = Default::default();
/// ```
///
/// 5. Deserialization / linear `Copy` forgery is rejected:
/// ```compile_fail
/// use crunch_delta_core::unified_cas_chunk::VerifiedUnifiedChunkGraph;
///
/// fn require_copy<T: Copy>() {}
/// require_copy::<VerifiedUnifiedChunkGraph>();
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedUnifiedChunkGraph {
    whole_file_root: [u8; 32],
    total_bytes: u64,
    chunks: Vec<UnifiedChunkSpan>,
    dedup_unique_chunks: usize,
}

impl VerifiedUnifiedChunkGraph {
    /// Verified whole-file BLAKE3-256 / Bao root digest of the contiguous blob.
    pub const fn whole_file_root(&self) -> [u8; 32] {
        self.whole_file_root
    }

    /// Verified exact total byte length of the blob.
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Verified ordered FastCDC + Bao chunk spans covering `0..total_bytes`.
    pub fn chunks(&self) -> &[UnifiedChunkSpan] {
        &self.chunks
    }

    /// Total number of chunk spans (including intra-blob dedup aliases).
    pub const fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Number of distinct chunk digests in this blob.
    pub const fn dedup_unique_chunks(&self) -> usize {
        self.dedup_unique_chunks
    }

    /// Total 16 KiB Bao Merkle verification groups across all chunk spans.
    pub fn total_bao_groups(&self) -> u64 {
        self.chunks.iter().fold(0u64, |acc, span| acc.saturating_add(u64::from(span.bao_group_count)))
    }

    /// Collects the exact set of unique chunk BLAKE3 digests present in this
    /// verified blob.
    pub fn unique_chunk_digests(&self) -> BTreeSet<[u8; 32]> {
        self.chunks.iter().map(|span| span.blake3_digest).collect()
    }

    /// Projects a shareable remote summary suitable for Iroh QUIC delta
    /// negotiation without duplicating the linear witness itself.
    pub fn summary(&self) -> UnifiedChunkGraphSummary {
        UnifiedChunkGraphSummary {
            whole_file_root: self.whole_file_root,
            total_bytes: self.total_bytes,
            dedup_unique_chunks: self.dedup_unique_chunks,
            bao_group_bytes: BAO_VERIFICATION_GROUP_BYTES,
            chunks: self.chunks.clone(),
        }
    }
}

/// Shareable metadata summary of a remote [`VerifiedUnifiedChunkGraph`] used
/// for delta planning and fail-closed reconstruction.
///
/// Summaries are untrusted until verified byte-for-byte via
/// [`reconstruct_verified_blob`] or [`verify_chunk_graph_from_chunks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedChunkGraphSummary {
    pub whole_file_root: [u8; 32],
    pub total_bytes: u64,
    pub dedup_unique_chunks: usize,
    pub bao_group_bytes: u64,
    pub chunks: Vec<UnifiedChunkSpan>,
}

/// Deterministically chunks `bytes` using Gear-hash FastCDC
/// ([`UNIFIED_CAS_FASTCDC_CONFIG`]), computes every per-chunk BLAKE3 digest and
/// Bao group count, and verifies the contiguous whole-file BLAKE3 root before
/// minting a linear [`VerifiedUnifiedChunkGraph`].
pub fn build_and_verify_unified_chunk_graph(bytes: &[u8]) -> Result<VerifiedUnifiedChunkGraph, UnifiedCasChunkError> {
    build_and_verify_unified_chunk_graph_with_config(bytes, UNIFIED_CAS_FASTCDC_CONFIG)
}

/// Deterministically chunks `bytes` using caller-specified `config`, computes
/// every per-chunk BLAKE3 digest and Bao group count, and verifies the
/// contiguous whole-file BLAKE3 root before minting a linear
/// [`VerifiedUnifiedChunkGraph`].
pub fn build_and_verify_unified_chunk_graph_with_config(
    bytes: &[u8],
    config: FastCdcConfig,
) -> Result<VerifiedUnifiedChunkGraph, UnifiedCasChunkError> {
    let recipe = chunk_bytes_fastcdc(bytes, config)?;
    let mut seen_digests = BTreeSet::new();
    let mut pairs = Vec::with_capacity(recipe.chunks.len());

    for (index, fastcdc_chunk) in recipe.chunks.iter().enumerate() {
        let chunk_index =
            u32::try_from(index).map_err(|_| UnifiedCasChunkError::ChunkCountOverflow { chunk_index: index })?;
        let slice = fastcdc_chunk.slice(bytes).ok_or(UnifiedCasChunkError::OffsetOverflow { chunk_index: index })?;
        let bao_group_count = UnifiedChunkSpan::expected_bao_groups(fastcdc_chunk.len)
            .ok_or(UnifiedCasChunkError::OffsetOverflow { chunk_index: index })?;
        let is_dedup_alias = !seen_digests.insert(fastcdc_chunk.blake3_digest);
        let span = UnifiedChunkSpan {
            chunk_index,
            offset: fastcdc_chunk.offset,
            len: fastcdc_chunk.len,
            bao_group_count,
            blake3_digest: fastcdc_chunk.blake3_digest,
            is_dedup_alias,
        };
        pairs.push((span, slice));
    }

    verify_chunk_graph_from_chunks(&pairs, recipe.payload_blake3)
}

/// Verifies an ordered sequence of `(UnifiedChunkSpan, chunk_bytes)` pairs
/// fail-closed, recomputing EVERY chunk BLAKE3 digest, Bao group count,
/// contiguous byte layout, dedup alias bit, and the contiguous whole-file
/// BLAKE3 root digest against `expected_root` before minting a linear
/// [`VerifiedUnifiedChunkGraph`].
pub fn verify_chunk_graph_from_chunks(
    chunks: &[(UnifiedChunkSpan, &[u8])],
    expected_root: [u8; 32],
) -> Result<VerifiedUnifiedChunkGraph, UnifiedCasChunkError> {
    let mut whole_file_hasher = blake3::Hasher::new();
    let mut seen_digests = BTreeSet::new();
    let mut verified_spans = Vec::with_capacity(chunks.len());
    let mut running_offset = 0u64;

    for (index, &(span, chunk_bytes)) in chunks.iter().enumerate() {
        let expected_index =
            u32::try_from(index).map_err(|_| UnifiedCasChunkError::ChunkCountOverflow { chunk_index: index })?;
        if span.chunk_index != expected_index {
            return Err(UnifiedCasChunkError::ChunkIndexMismatch {
                expected: expected_index,
                actual: span.chunk_index,
            });
        }
        if span.len == 0 {
            return Err(UnifiedCasChunkError::EmptyChunkSpan { chunk_index: index });
        }
        if span.offset != running_offset {
            return Err(UnifiedCasChunkError::NonContiguousOffset {
                chunk_index: index,
                expected_offset: running_offset,
                actual_offset: span.offset,
            });
        }
        let expected_len_usize = usize::try_from(span.len).map_err(|_| UnifiedCasChunkError::ChunkLengthMismatch {
            chunk_index: index,
            expected_len: span.len,
            actual_len: chunk_bytes.len(),
        })?;
        if chunk_bytes.len() != expected_len_usize {
            return Err(UnifiedCasChunkError::ChunkLengthMismatch {
                chunk_index: index,
                expected_len: span.len,
                actual_len: chunk_bytes.len(),
            });
        }
        let expected_groups = UnifiedChunkSpan::expected_bao_groups(span.len)
            .ok_or(UnifiedCasChunkError::OffsetOverflow { chunk_index: index })?;
        if span.bao_group_count != expected_groups {
            return Err(UnifiedCasChunkError::BaoGroupCountMismatch {
                chunk_index: index,
                expected: expected_groups,
                actual: span.bao_group_count,
            });
        }

        let actual_digest = *blake3::hash(chunk_bytes).as_bytes();
        if actual_digest != span.blake3_digest {
            return Err(UnifiedCasChunkError::ChunkDigestMismatch {
                chunk_index: index,
                expected: span.blake3_digest,
                actual: actual_digest,
            });
        }

        let expected_alias = !seen_digests.insert(actual_digest);
        if span.is_dedup_alias != expected_alias {
            return Err(UnifiedCasChunkError::DedupAliasFlagMismatch {
                chunk_index: index,
                expected: expected_alias,
                actual: span.is_dedup_alias,
            });
        }

        whole_file_hasher.update(chunk_bytes);
        running_offset = span.end_offset().ok_or(UnifiedCasChunkError::OffsetOverflow { chunk_index: index })?;
        verified_spans.push(span);
    }

    let actual_root = *whole_file_hasher.finalize().as_bytes();
    if actual_root != expected_root {
        return Err(UnifiedCasChunkError::WholeFileRootMismatch {
            expected: expected_root,
            actual: actual_root,
        });
    }

    Ok(VerifiedUnifiedChunkGraph {
        whole_file_root: actual_root,
        total_bytes: running_offset,
        chunks: verified_spans,
        dedup_unique_chunks: seen_digests.len(),
    })
}

/// Unique missing chunk scheduled for Iroh QUIC transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UnifiedFetchChunk {
    pub blake3_digest: [u8; 32],
    pub byte_len: u32,
    pub bao_group_count: u16,
    pub first_chunk_index: u32,
    pub occurrence_count: u32,
}

/// Minimal Iroh QUIC delta transfer plan computed from a remote
/// [`UnifiedChunkGraphSummary`] and the set of locally available CAS chunk
/// digests.
#[derive(Debug, Clone, PartialEq)]
pub struct UnifiedIrohDeltaPlan {
    pub whole_file_root: [u8; 32],
    pub total_bytes: u64,
    pub reused_bytes: u64,
    pub wire_bytes: u64,
    pub reused_chunks: usize,
    pub missing_unique_chunks: usize,
    pub intra_blob_dedup_chunks: usize,
    pub reuse_ratio_bps: u16,
    pub wire_reduction_x: f64,
    pub missing_chunks: Vec<UnifiedFetchChunk>,
}

impl UnifiedIrohDeltaPlan {
    /// Local reuse fraction as a percentage in `[0.0, 100.0]`.
    pub fn reuse_ratio_pct(&self) -> f64 {
        if self.total_bytes == 0 {
            return 100.0;
        }
        (self.reused_bytes as f64) * 100.0 / (self.total_bytes as f64)
    }
}

/// Computes the exact minimal set of missing chunks to fetch over Iroh QUIC and
/// exact local-reuse / wire-reduction accounting.
///
/// Any chunk digest already present in `local_digests` is reused locally. Any
/// missing digest appearing multiple times in `remote_summary` is scheduled for
/// wire transfer only once, with subsequent occurrences counted as reused.
pub fn plan_unified_iroh_delta(
    remote_summary: &UnifiedChunkGraphSummary,
    local_digests: &BTreeSet<[u8; 32]>,
) -> UnifiedIrohDeltaPlan {
    let mut scheduled_index: BTreeMap<[u8; 32], usize> = BTreeMap::new();
    let mut missing_chunks: Vec<UnifiedFetchChunk> = Vec::new();
    let mut reused_bytes = 0u64;
    let mut wire_bytes = 0u64;
    let mut reused_chunks = 0usize;
    let mut intra_blob_dedup_chunks = 0usize;

    for span in &remote_summary.chunks {
        let len_u64 = u64::from(span.len);
        if local_digests.contains(&span.blake3_digest) {
            reused_bytes = reused_bytes.saturating_add(len_u64);
            reused_chunks = reused_chunks.saturating_add(1);
        } else if let Some(&existing_pos) = scheduled_index.get(&span.blake3_digest) {
            reused_bytes = reused_bytes.saturating_add(len_u64);
            reused_chunks = reused_chunks.saturating_add(1);
            intra_blob_dedup_chunks = intra_blob_dedup_chunks.saturating_add(1);
            if let Some(entry) = missing_chunks.get_mut(existing_pos) {
                entry.occurrence_count = entry.occurrence_count.saturating_add(1);
            }
        } else {
            let next_pos = missing_chunks.len();
            scheduled_index.insert(span.blake3_digest, next_pos);
            wire_bytes = wire_bytes.saturating_add(len_u64);
            missing_chunks.push(UnifiedFetchChunk {
                blake3_digest: span.blake3_digest,
                byte_len: span.len,
                bao_group_count: span.bao_group_count,
                first_chunk_index: span.chunk_index,
                occurrence_count: 1,
            });
        }
    }

    let total_bytes = reused_bytes.saturating_add(wire_bytes);
    let reuse_ratio_bps = match u128::from(total_bytes) {
        0 => 10_000,
        denom => {
            let scaled = u128::from(reused_bytes).saturating_mul(u128::from(BASIS_POINTS_SCALE));
            u16::try_from(scaled / denom).unwrap_or(10_000)
        }
    };
    let wire_reduction_x = if total_bytes == 0 {
        1.0
    } else if wire_bytes == 0 {
        total_bytes as f64
    } else {
        (total_bytes as f64) / (wire_bytes as f64)
    };

    UnifiedIrohDeltaPlan {
        whole_file_root: remote_summary.whole_file_root,
        total_bytes,
        reused_bytes,
        wire_bytes,
        reused_chunks,
        missing_unique_chunks: missing_chunks.len(),
        intra_blob_dedup_chunks,
        reuse_ratio_bps,
        wire_reduction_x,
        missing_chunks,
    }
}

/// Assembles local + fetched chunks matching `summary`, verifies every single
/// chunk BLAKE3 digest, Bao group count, contiguous span layout, and the
/// contiguous whole-file BLAKE3 root fail-closed, and returns the minted linear
/// [`VerifiedUnifiedChunkGraph`] together with the exact reconstructed bytes.
pub fn reconstruct_verified_blob(
    summary: &UnifiedChunkGraphSummary,
    local_chunks: &BTreeMap<[u8; 32], &[u8]>,
    fetched_chunks: &BTreeMap<[u8; 32], &[u8]>,
) -> Result<(VerifiedUnifiedChunkGraph, Vec<u8>), UnifiedCasChunkError> {
    let mut resolved_pairs = Vec::with_capacity(summary.chunks.len());

    for (index, &span) in summary.chunks.iter().enumerate() {
        let bytes = local_chunks
            .get(&span.blake3_digest)
            .or_else(|| fetched_chunks.get(&span.blake3_digest))
            .copied()
            .ok_or(UnifiedCasChunkError::MissingChunk {
                chunk_index: index,
                blake3_digest: span.blake3_digest,
            })?;
        resolved_pairs.push((span, bytes));
    }

    let verified = verify_chunk_graph_from_chunks(&resolved_pairs, summary.whole_file_root)?;
    if verified.total_bytes() != summary.total_bytes {
        return Err(UnifiedCasChunkError::TotalBytesMismatch {
            expected: summary.total_bytes,
            actual: verified.total_bytes(),
        });
    }
    if verified.dedup_unique_chunks() != summary.dedup_unique_chunks {
        return Err(UnifiedCasChunkError::UniqueChunkCountMismatch {
            expected: summary.dedup_unique_chunks,
            actual: verified.dedup_unique_chunks(),
        });
    }

    let capacity = usize::try_from(verified.total_bytes()).unwrap_or(0);
    let mut output = Vec::with_capacity(capacity);
    for (_, bytes) in resolved_pairs {
        output.extend_from_slice(bytes);
    }

    Ok((verified, output))
}

/// Pure O(1) Copy-on-Write (CoW) / hardlink promotion strategy for landing a
/// verified unified CAS blob into the local store without redundant copying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CowPromotionMode {
    /// Whole verified blob already exists on the same filesystem: promote via
    /// a single O(1) `hard_link` syscall (0 data bytes copied, 0 wire bytes).
    HardlinkWholeBlob,
    /// All verified chunks exist locally on a reflink-capable filesystem:
    /// assemble via O(chunks) CoW extent clones (0 physical blocks duplicated).
    ReflinkAssembleChunks,
    /// All verified chunks exist locally without reflink support: assemble
    /// sequentially from local CAS chunks (0 wire bytes).
    LocalChunkCopyAssemble,
    /// Missing chunks must be fetched via Iroh QUIC and verified before local
    /// promotion.
    FetchMissingThenPromote,
}

/// Deterministic O(1) CoW promotion plan derived from a
/// [`UnifiedChunkGraphSummary`] and local CAS filesystem capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CowPromotionDecision {
    pub mode: CowPromotionMode,
    pub whole_file_root: [u8; 32],
    pub estimated_copy_bytes: u64,
    pub wire_fetch_bytes: u64,
    pub missing_chunk_count: usize,
}

/// Computes the optimal O(1) CoW / hardlink promotion path for a verified blob
/// summary given local CAS state and filesystem capabilities.
pub fn plan_cow_promotion(
    summary: &UnifiedChunkGraphSummary,
    local_digests: &BTreeSet<[u8; 32]>,
    local_whole_blob_present: bool,
    same_filesystem: bool,
    reflink_supported: bool,
) -> CowPromotionDecision {
    if local_whole_blob_present && same_filesystem {
        return CowPromotionDecision {
            mode: CowPromotionMode::HardlinkWholeBlob,
            whole_file_root: summary.whole_file_root,
            estimated_copy_bytes: 0,
            wire_fetch_bytes: 0,
            missing_chunk_count: 0,
        };
    }

    let delta_plan = plan_unified_iroh_delta(summary, local_digests);
    if delta_plan.missing_unique_chunks > 0 {
        return CowPromotionDecision {
            mode: CowPromotionMode::FetchMissingThenPromote,
            whole_file_root: summary.whole_file_root,
            estimated_copy_bytes: if reflink_supported && same_filesystem {
                delta_plan.wire_bytes
            } else {
                delta_plan.total_bytes
            },
            wire_fetch_bytes: delta_plan.wire_bytes,
            missing_chunk_count: delta_plan.missing_unique_chunks,
        };
    }

    if reflink_supported && same_filesystem {
        CowPromotionDecision {
            mode: CowPromotionMode::ReflinkAssembleChunks,
            whole_file_root: summary.whole_file_root,
            estimated_copy_bytes: 0,
            wire_fetch_bytes: 0,
            missing_chunk_count: 0,
        }
    } else {
        CowPromotionDecision {
            mode: CowPromotionMode::LocalChunkCopyAssemble,
            whole_file_root: summary.whole_file_root,
            estimated_copy_bytes: delta_plan.total_bytes,
            wire_fetch_bytes: 0,
            missing_chunk_count: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    fn xof_blob(len: usize, label: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        blake3::Hasher::new().update(label).finalize_xof().fill(&mut buf);
        buf
    }

    fn index_chunk_slices<'a>(graph: &VerifiedUnifiedChunkGraph, payload: &'a [u8]) -> BTreeMap<[u8; 32], &'a [u8]> {
        let mut map = BTreeMap::new();
        for span in graph.chunks() {
            let start = usize::try_from(span.offset).expect("offset fits usize");
            let end = start + usize::try_from(span.len).expect("len fits usize");
            map.insert(span.blake3_digest, &payload[start..end]);
        }
        map
    }

    #[test]
    fn four_mib_one_byte_mutation_reuses_over_97_pct_and_reconstructs_identically() {
        const FOUR_MIB: usize = 4 * 1024 * 1024;
        let base_blob = xof_blob(FOUR_MIB, b"mantle-iroh-l3-4mib-binary-v1");
        let mut mutated_blob = base_blob.clone();
        // Flip 1 byte in the middle of the 4 MiB binary.
        mutated_blob[FOUR_MIB / 2] ^= 0x01;

        let base_graph = build_and_verify_unified_chunk_graph(&base_blob).expect("base graph must verify");
        let mutated_graph = build_and_verify_unified_chunk_graph(&mutated_blob).expect("mutated graph must verify");
        assert_ne!(base_graph.whole_file_root(), mutated_graph.whole_file_root());
        assert_eq!(mutated_graph.total_bytes(), FOUR_MIB as u64);

        let local_digests = base_graph.unique_chunk_digests();
        let remote_summary = mutated_graph.summary();
        let plan = plan_unified_iroh_delta(&remote_summary, &local_digests);

        assert_eq!(plan.total_bytes, FOUR_MIB as u64);
        assert_eq!(plan.reused_bytes + plan.wire_bytes, plan.total_bytes);
        assert!(
            plan.reuse_ratio_bps > 9_700,
            "expected > 97% local reuse, got {} bps ({:.2}%), wire_bytes={}, wire_reduction_x={:.2}",
            plan.reuse_ratio_bps,
            plan.reuse_ratio_pct(),
            plan.wire_bytes,
            plan.wire_reduction_x
        );
        assert!(
            plan.wire_bytes * 100 < plan.total_bytes * 3,
            "expected < 3% wire bytes, got {} / {}",
            plan.wire_bytes,
            plan.total_bytes
        );
        assert!(plan.wire_reduction_x > 33.0);
        assert!(!plan.missing_chunks.is_empty());

        let local_chunks = index_chunk_slices(&base_graph, &base_blob);
        let all_remote_chunks = index_chunk_slices(&mutated_graph, &mutated_blob);
        let fetched_chunks: BTreeMap<[u8; 32], &[u8]> = plan
            .missing_chunks
            .iter()
            .map(|missing| {
                let bytes =
                    *all_remote_chunks.get(&missing.blake3_digest).expect("missing chunk must exist in remote blob");
                (missing.blake3_digest, bytes)
            })
            .collect();

        let (reconstructed_graph, reconstructed_bytes) =
            reconstruct_verified_blob(&remote_summary, &local_chunks, &fetched_chunks)
                .expect("delta reconstruction must verify fail-closed");

        assert_eq!(reconstructed_bytes, mutated_blob);
        assert_eq!(reconstructed_graph.whole_file_root(), mutated_graph.whole_file_root());
        assert_eq!(reconstructed_graph.total_bytes(), mutated_graph.total_bytes());
        assert_eq!(reconstructed_graph.chunks(), mutated_graph.chunks());
        assert_eq!(reconstructed_graph.dedup_unique_chunks(), mutated_graph.dedup_unique_chunks());
        std::println!(
            "4MiB 1-byte mutation metrics: total_bytes={} reused_bytes={} wire_bytes={} reuse_bps={} ({:.2}%) wire_reduction_x={:.2}x chunks={} unique={} missing_unique={} bao_groups={}",
            plan.total_bytes,
            plan.reused_bytes,
            plan.wire_bytes,
            plan.reuse_ratio_bps,
            plan.reuse_ratio_pct(),
            plan.wire_reduction_x,
            mutated_graph.chunk_count(),
            mutated_graph.dedup_unique_chunks(),
            plan.missing_unique_chunks,
            mutated_graph.total_bao_groups(),
        );
    }

    #[test]
    fn rejects_one_bit_tampered_fetched_or_local_chunk_fail_closed() {
        const FOUR_MIB: usize = 4 * 1024 * 1024;
        let base_blob = xof_blob(FOUR_MIB, b"mantle-iroh-l3-tamper-base");
        let mut mutated_blob = base_blob.clone();
        mutated_blob[FOUR_MIB / 3] ^= 0x80;

        let base_graph = build_and_verify_unified_chunk_graph(&base_blob).expect("base graph");
        let mutated_graph = build_and_verify_unified_chunk_graph(&mutated_blob).expect("mutated graph");
        let remote_summary = mutated_graph.summary();
        let plan = plan_unified_iroh_delta(&remote_summary, &base_graph.unique_chunk_digests());

        let local_chunks = index_chunk_slices(&base_graph, &base_blob);
        let all_remote_chunks = index_chunk_slices(&mutated_graph, &mutated_blob);

        // Tamper 1 bit in the first fetched chunk.
        let target_missing = plan.missing_chunks[0].blake3_digest;
        let mut tampered_wire_buf = all_remote_chunks[&target_missing].to_vec();
        tampered_wire_buf[0] ^= 0x01;

        let mut fetched_chunks: BTreeMap<[u8; 32], &[u8]> = plan
            .missing_chunks
            .iter()
            .map(|missing| (missing.blake3_digest, all_remote_chunks[&missing.blake3_digest]))
            .collect();
        fetched_chunks.insert(target_missing, tampered_wire_buf.as_slice());

        let err = reconstruct_verified_blob(&remote_summary, &local_chunks, &fetched_chunks)
            .expect_err("1-bit tampered wire chunk MUST be rejected fail-closed");
        assert!(matches!(err, UnifiedCasChunkError::ChunkDigestMismatch { .. }));

        // Tamper 1 bit in a locally cached chunk as well.
        let untouched_local_digest = base_graph.chunks()[0].blake3_digest;
        let mut tampered_local_buf = local_chunks[&untouched_local_digest].to_vec();
        tampered_local_buf[0] ^= 0x01;
        let mut corrupted_local_chunks = local_chunks.clone();
        corrupted_local_chunks.insert(untouched_local_digest, tampered_local_buf.as_slice());

        let clean_fetched: BTreeMap<[u8; 32], &[u8]> = plan
            .missing_chunks
            .iter()
            .map(|missing| (missing.blake3_digest, all_remote_chunks[&missing.blake3_digest]))
            .collect();

        let local_err = reconstruct_verified_blob(&remote_summary, &corrupted_local_chunks, &clean_fetched)
            .expect_err("1-bit tampered local chunk MUST be rejected fail-closed");
        assert!(matches!(local_err, UnifiedCasChunkError::ChunkDigestMismatch { .. }));
    }

    #[test]
    fn verify_chunk_graph_from_chunks_rejects_missing_corrupted_and_wrong_root() {
        let payload = xof_blob(128 * 1024, b"mantle-iroh-l3-verify-edges");
        let graph = build_and_verify_unified_chunk_graph(&payload).expect("graph verifies");
        let summary = graph.summary();

        let pairs: Vec<(UnifiedChunkSpan, &[u8])> = summary
            .chunks
            .iter()
            .map(|&span| {
                let start = usize::try_from(span.offset).expect("offset");
                let end = start + usize::try_from(span.len).expect("len");
                (span, &payload[start..end])
            })
            .collect();

        // Wrong whole-file root must fail closed.
        let mut bad_root = summary.whole_file_root;
        bad_root[31] ^= 0x01;
        let root_err = verify_chunk_graph_from_chunks(&pairs, bad_root).expect_err("wrong root must fail");
        assert!(matches!(root_err, UnifiedCasChunkError::WholeFileRootMismatch { .. }));

        // Dropping the final chunk must fail closed on root mismatch.
        let truncated = &pairs[..pairs.len() - 1];
        let trunc_err =
            verify_chunk_graph_from_chunks(truncated, summary.whole_file_root).expect_err("missing tail must fail");
        assert!(matches!(trunc_err, UnifiedCasChunkError::WholeFileRootMismatch { .. }));

        // Dropping a middle chunk must fail closed on index/offset check.
        if pairs.len() >= 3 {
            let mut gap_pairs = pairs.clone();
            gap_pairs.remove(1);
            let gap_err =
                verify_chunk_graph_from_chunks(&gap_pairs, summary.whole_file_root).expect_err("gap must fail");
            assert!(matches!(gap_err, UnifiedCasChunkError::ChunkIndexMismatch { .. }));
        }

        // Missing chunk in reconstruct_verified_blob must fail closed.
        let empty_map = BTreeMap::new();
        let miss_err = reconstruct_verified_blob(&summary, &empty_map, &empty_map).expect_err("missing chunk fails");
        assert!(matches!(miss_err, UnifiedCasChunkError::MissingChunk { chunk_index: 0, .. }));
    }

    #[test]
    fn intra_blob_duplicate_chunks_dedup_on_wire_and_count_unique_chunks() {
        let block = xof_blob(32 * 1024, b"mantle-iroh-l3-repeating-block");
        let mut repeated = Vec::with_capacity(block.len() * 4);
        for _ in 0..4 {
            repeated.extend_from_slice(&block);
        }

        let graph = build_and_verify_unified_chunk_graph(&repeated).expect("repeated blob verifies");
        assert!(
            graph.dedup_unique_chunks() < graph.chunk_count(),
            "expected intra-blob dedup: unique={} total={}",
            graph.dedup_unique_chunks(),
            graph.chunk_count()
        );
        assert!(graph.total_bao_groups() > 0);

        let summary = graph.summary();
        let empty_local = BTreeSet::new();
        let plan = plan_unified_iroh_delta(&summary, &empty_local);

        assert_eq!(plan.missing_unique_chunks, graph.dedup_unique_chunks());
        assert!(plan.intra_blob_dedup_chunks > 0);
        assert!(plan.wire_bytes < plan.total_bytes);
        assert_eq!(plan.reused_bytes + plan.wire_bytes, plan.total_bytes);
        assert!(plan.wire_reduction_x > 1.0);
    }

    #[test]
    fn empty_blob_and_cow_promotion_modes_behave_deterministically() {
        let empty_graph = build_and_verify_unified_chunk_graph(b"").expect("empty blob verifies");
        assert_eq!(empty_graph.total_bytes(), 0);
        assert_eq!(empty_graph.chunk_count(), 0);
        assert_eq!(empty_graph.dedup_unique_chunks(), 0);
        assert_eq!(empty_graph.whole_file_root(), *blake3::hash(b"").as_bytes());

        let payload = xof_blob(96 * 1024, b"mantle-iroh-l3-cow-modes");
        let graph = build_and_verify_unified_chunk_graph(&payload).expect("graph");
        let summary = graph.summary();
        let all_digests = graph.unique_chunk_digests();
        let empty_digests = BTreeSet::new();

        let hardlink = plan_cow_promotion(&summary, &empty_digests, true, true, false);
        assert_eq!(hardlink.mode, CowPromotionMode::HardlinkWholeBlob);
        assert_eq!(hardlink.estimated_copy_bytes, 0);
        assert_eq!(hardlink.wire_fetch_bytes, 0);

        let reflink = plan_cow_promotion(&summary, &all_digests, false, true, true);
        assert_eq!(reflink.mode, CowPromotionMode::ReflinkAssembleChunks);
        assert_eq!(reflink.estimated_copy_bytes, 0);
        assert_eq!(reflink.wire_fetch_bytes, 0);

        let copy_local = plan_cow_promotion(&summary, &all_digests, false, false, false);
        assert_eq!(copy_local.mode, CowPromotionMode::LocalChunkCopyAssemble);
        assert_eq!(copy_local.estimated_copy_bytes, summary.total_bytes);
        assert_eq!(copy_local.wire_fetch_bytes, 0);

        let fetch = plan_cow_promotion(&summary, &empty_digests, false, true, true);
        assert_eq!(fetch.mode, CowPromotionMode::FetchMissingThenPromote);
        assert_eq!(fetch.missing_chunk_count, graph.dedup_unique_chunks());
        assert!(fetch.wire_fetch_bytes > 0);
    }
}
