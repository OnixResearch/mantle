#![forbid(unsafe_code)]

//! Std-facing FastCDC chunker and BLAKE3/Merkle-verified chunk delta engine.
//!
//! Wraps the `#![no_std]` FastCDC core in `crunch_delta_core::fastcdc` with
//! per-chunk BLAKE3 digests, a Bao-style binary BLAKE3 Merkle root over the
//! chunk sequence, and fail-closed reconstruction verification.

use std::collections::HashMap;

use crunch_delta_core::ChunkDeltaStats;
use crunch_delta_core::ChunkDeltaStep;
use crunch_delta_core::ChunkDigestEntry;
use crunch_delta_core::ChunkSpan;
use crunch_delta_core::FastCdcConfig;
use crunch_delta_core::FastCdcConfigError;
use crunch_delta_core::chunk_bytes;
use crunch_delta_core::plan_chunk_delta;
use serde::Deserialize;
use serde::Serialize;

const MERKLE_EMPTY_DOMAIN: &[u8] = b"crunch-delta:merkle-empty:v1";
const MERKLE_LEAF_DOMAIN: &[u8] = b"crunch-delta:merkle-leaf:v1";
const MERKLE_NODE_DOMAIN: &[u8] = b"crunch-delta:merkle-node:v1";

/// Deterministic FastCDC chunker wired with BLAKE3 chunk digests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastCdcChunker {
    config: FastCdcConfig,
}

impl FastCdcChunker {
    /// Creates a validated [`FastCdcChunker`] fail-closed.
    pub fn new(config: FastCdcConfig) -> Result<Self, FastCdcConfigError> {
        config.validate()?;
        Ok(Self { config })
    }

    /// Creates a chunker with the default 16 KiB preset (`4 KiB / 16 KiB / 64 KiB`).
    pub const fn default_16k() -> Self {
        Self {
            config: FastCdcConfig::DEFAULT_16K,
        }
    }

    /// Creates a chunker with the 4 KiB preset (`1 KiB / 4 KiB / 16 KiB`).
    pub const fn small_4k() -> Self {
        Self {
            config: FastCdcConfig::SMALL_4K,
        }
    }

    /// Returns the validated [`FastCdcConfig`] used by this chunker.
    pub const fn config(&self) -> FastCdcConfig {
        self.config
    }

    /// Partitions `data` into lossless content-defined [`ChunkSpan`]s.
    pub fn chunk_spans(&self, data: &[u8]) -> Result<Vec<ChunkSpan>, FastCdcConfigError> {
        chunk_bytes(data, self.config)
    }

    /// Partitions `data` into content-defined chunks and computes each chunk's
    /// BLAKE3 digest.
    pub fn chunk_with_digests(&self, data: &[u8]) -> Result<Vec<ChunkDigestEntry>, FastCdcConfigError> {
        let spans = self.chunk_spans(data)?;
        let mut entries = Vec::with_capacity(spans.len());
        for span in spans {
            if let Some(chunk_slice) = span.slice(data) {
                let digest = *blake3::hash(chunk_slice).as_bytes();
                entries.push(ChunkDigestEntry { digest, span });
            }
        }
        debug_assert_eq!(entries.len(), entries.capacity());
        Ok(entries)
    }

    /// Chunks `old` and `new` and builds a cryptographically verifiable chunk
    /// delta.
    pub fn chunk_and_diff(&self, old: &[u8], new: &[u8]) -> Result<VerifiedChunkDelta, FastCdcConfigError> {
        chunk_and_diff_bytes(old, new, self.config)
    }
}

impl Default for FastCdcChunker {
    fn default() -> Self {
        Self::default_16k()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "FastCdcConfig", deny_unknown_fields)]
struct FastCdcConfigSerde {
    min_size: usize,
    avg_size: usize,
    max_size: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ChunkDeltaStats", deny_unknown_fields)]
struct ChunkDeltaStatsSerde {
    reused_chunks: u64,
    transferred_chunks: u64,
    reused_bytes: u64,
    transferred_bytes: u64,
    savings_bps: u16,
}

/// Ordered chunk reference inside a [`VerifiedChunkDelta`] reconstruction
/// recipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkRecipeEntry {
    pub digest: [u8; 32],
    pub len: usize,
}

/// Self-describing chunk payload transmitted across the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransmittedChunk {
    pub digest: [u8; 32],
    pub bytes: Vec<u8>,
}

/// Verifiable chunk-level delta between an `old` base blob and a `new` target
/// blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedChunkDelta {
    #[serde(with = "FastCdcConfigSerde")]
    pub config: FastCdcConfig,
    pub recipe: Vec<ChunkRecipeEntry>,
    pub transmitted_chunks: Vec<TransmittedChunk>,
    pub chunk_merkle_root: [u8; 32],
    pub expected_root_digest: [u8; 32],
    pub expected_total_bytes: usize,
    #[serde(with = "ChunkDeltaStatsSerde")]
    pub stats: ChunkDeltaStats,
}

/// Fail-closed verification errors returned by [`reconstruct_and_verify`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeltaVerifyError {
    #[error("invalid FastCDC config: {0}")]
    InvalidConfig(#[from] FastCdcConfigError),
    #[error("chunk Merkle root mismatch")]
    ChunkMerkleRootMismatch { expected: [u8; 32], actual: [u8; 32] },
    #[error("transmitted chunk {index} failed BLAKE3 digest verification")]
    ChunkDigestMismatch {
        index: usize,
        expected: [u8; 32],
        actual: [u8; 32],
    },
    #[error("recipe chunk {index} missing from both local base and transmitted delta")]
    MissingChunk { index: usize, digest: [u8; 32] },
    #[error("recipe chunk {index} length mismatch: expected {expected} bytes, got {actual}")]
    ChunkLengthMismatch {
        index: usize,
        expected: usize,
        actual: usize,
    },
    #[error("reconstructed payload length mismatch: expected {expected} bytes, got {actual}")]
    TotalLengthMismatch { expected: usize, actual: usize },
    #[error("reconstructed output failed whole-blob BLAKE3 root digest verification")]
    RootDigestMismatch { expected: [u8; 32], actual: [u8; 32] },
}

/// Computes a deterministic, domain-separated binary BLAKE3 Merkle root over an
/// ordered chunk recipe (Bao-style left-balanced tree reduction).
pub fn compute_chunk_merkle_root(recipe: &[ChunkRecipeEntry]) -> [u8; 32] {
    if recipe.is_empty() {
        return *blake3::hash(MERKLE_EMPTY_DOMAIN).as_bytes();
    }

    let mut level: Vec<[u8; 32]> = recipe.iter().map(hash_merkle_leaf).collect();
    debug_assert!(!level.is_empty());
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        let mut pairs = level.chunks_exact(2);
        for pair in &mut pairs {
            next.push(hash_merkle_node(MerklePair {
                left: &pair[0],
                right: &pair[1],
            }));
        }
        if let Some(odd) = pairs.remainder().first() {
            next.push(*odd);
        }
        level = next;
    }

    debug_assert_eq!(level.len(), 1);
    level[0]
}

fn hash_merkle_leaf(entry: &ChunkRecipeEntry) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(MERKLE_LEAF_DOMAIN);
    let len_u64 = usize_len_to_u64(entry.len);
    hasher.update(&len_u64.to_le_bytes());
    hasher.update(&entry.digest);
    *hasher.finalize().as_bytes()
}

struct MerklePair<'a> {
    left: &'a [u8; 32],
    right: &'a [u8; 32],
}

fn hash_merkle_node(pair: MerklePair<'_>) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(MERKLE_NODE_DOMAIN);
    hasher.update(pair.left);
    hasher.update(pair.right);
    *hasher.finalize().as_bytes()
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

/// Chunks `old` and `new` with FastCDC, plans the minimal chunk-level delta,
/// and packages only the missing chunks alongside BLAKE3 chunk digests, the
/// chunk Merkle root, and the expected whole-blob BLAKE3 root digest.
pub fn chunk_and_diff_bytes(
    old: &[u8],
    new: &[u8],
    cfg: FastCdcConfig,
) -> Result<VerifiedChunkDelta, FastCdcConfigError> {
    let chunker = FastCdcChunker::new(cfg)?;
    let old_entries = chunker.chunk_with_digests(old)?;
    let old_digests: Vec<[u8; 32]> = old_entries.iter().map(|entry| entry.digest).collect();
    let new_entries = chunker.chunk_with_digests(new)?;

    let plan = plan_chunk_delta(&old_digests, &new_entries);

    let mut recipe = Vec::with_capacity(new_entries.len());
    let transmitted_chunk_count = usize::try_from(plan.stats.transferred_chunks).unwrap_or(new_entries.len());
    let mut transmitted_chunks = Vec::with_capacity(transmitted_chunk_count);

    for step in &plan.steps {
        match *step {
            ChunkDeltaStep::Reuse { digest, len } => {
                recipe.push(ChunkRecipeEntry { digest, len });
            }
            ChunkDeltaStep::Transfer { digest, span } => {
                recipe.push(ChunkRecipeEntry { digest, len: span.len });
                if let Some(chunk_slice) = span.slice(new) {
                    transmitted_chunks.push(TransmittedChunk {
                        digest,
                        bytes: chunk_slice.to_vec(),
                    });
                }
            }
        }
    }

    let chunk_merkle_root = compute_chunk_merkle_root(&recipe);
    let expected_root_digest = *blake3::hash(new).as_bytes();

    debug_assert_eq!(usize_len_to_u64(transmitted_chunks.len()), plan.stats.transferred_chunks);

    Ok(VerifiedChunkDelta {
        config: cfg,
        recipe,
        transmitted_chunks,
        chunk_merkle_root,
        expected_root_digest,
        expected_total_bytes: new.len(),
        stats: plan.stats,
    })
}

/// Reconstructs the target byte sequence from `old` and `delta`, failing closed
/// if:
/// 1. `delta.config` is invalid,
/// 2. `delta.chunk_merkle_root` does not match `delta.recipe`,
/// 3. any transmitted chunk fails BLAKE3 digest verification on arrival,
/// 4. any recipe chunk is missing or has an unexpected byte length, or
/// 5. the reconstructed output length or whole-blob BLAKE3 root digest differs from
///    `delta.expected_root_digest`.
pub fn reconstruct_and_verify(old: &[u8], delta: &VerifiedChunkDelta) -> Result<Vec<u8>, DeltaVerifyError> {
    let chunker = FastCdcChunker::new(delta.config)?;

    let actual_merkle_root = compute_chunk_merkle_root(&delta.recipe);
    if actual_merkle_root != delta.chunk_merkle_root {
        return Err(DeltaVerifyError::ChunkMerkleRootMismatch {
            expected: delta.chunk_merkle_root,
            actual: actual_merkle_root,
        });
    }
    debug_assert_eq!(actual_merkle_root, delta.chunk_merkle_root);

    let verified_transmitted = verify_transmitted_chunks(&delta.transmitted_chunks)?;
    let local_chunks = index_local_chunks(&chunker, old)?;

    let mut output = Vec::with_capacity(delta.expected_total_bytes);
    for (index, entry) in delta.recipe.iter().enumerate() {
        let bytes = verified_transmitted
            .get(&entry.digest)
            .copied()
            .or_else(|| local_chunks.get(&entry.digest).copied())
            .ok_or(DeltaVerifyError::MissingChunk {
                index,
                digest: entry.digest,
            })?;
        if bytes.len() != entry.len {
            return Err(DeltaVerifyError::ChunkLengthMismatch {
                index,
                expected: entry.len,
                actual: bytes.len(),
            });
        }
        output.extend_from_slice(bytes);
    }

    if output.len() != delta.expected_total_bytes {
        return Err(DeltaVerifyError::TotalLengthMismatch {
            expected: delta.expected_total_bytes,
            actual: output.len(),
        });
    }
    debug_assert_eq!(output.len(), delta.expected_total_bytes);

    let actual_root_digest = *blake3::hash(&output).as_bytes();
    if actual_root_digest != delta.expected_root_digest {
        return Err(DeltaVerifyError::RootDigestMismatch {
            expected: delta.expected_root_digest,
            actual: actual_root_digest,
        });
    }

    Ok(output)
}

fn verify_transmitted_chunks(chunks: &[TransmittedChunk]) -> Result<HashMap<[u8; 32], &[u8]>, DeltaVerifyError> {
    let mut verified = HashMap::with_capacity(chunks.len());
    for (index, chunk) in chunks.iter().enumerate() {
        let actual = *blake3::hash(&chunk.bytes).as_bytes();
        if actual != chunk.digest {
            return Err(DeltaVerifyError::ChunkDigestMismatch {
                index,
                expected: chunk.digest,
                actual,
            });
        }
        let _prev = verified.insert(chunk.digest, chunk.bytes.as_slice());
    }
    Ok(verified)
}

fn index_local_chunks<'a>(
    chunker: &FastCdcChunker,
    old: &'a [u8],
) -> Result<HashMap<[u8; 32], &'a [u8]>, DeltaVerifyError> {
    let spans = chunker.chunk_spans(old)?;
    let mut local = HashMap::with_capacity(spans.len());
    for span in spans {
        if let Some(chunk_slice) = span.slice(old) {
            let digest = *blake3::hash(chunk_slice).as_bytes();
            let _prev = local.entry(digest).or_insert(chunk_slice);
        }
    }
    Ok(local)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_MIB: usize = 2 * 1024 * 1024;

    fn deterministic_binary(len: usize, seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut state = seed;
        for _ in 0..len {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            out.push((state >> 56) as u8);
        }
        out
    }

    fn assert_verified_roundtrip(old: &[u8], new: &[u8], cfg: FastCdcConfig) -> VerifiedChunkDelta {
        let delta = chunk_and_diff_bytes(old, new, cfg).expect("valid config must produce delta");
        assert_eq!(delta.stats.total_bytes(), new.len() as u64);
        assert_eq!(delta.transmitted_chunks.len() as u64, delta.stats.transferred_chunks);
        let wire_bytes: u64 = delta.transmitted_chunks.iter().map(|c| c.bytes.len() as u64).sum();
        assert_eq!(wire_bytes, delta.stats.transferred_bytes);

        let reconstructed = reconstruct_and_verify(old, &delta).expect("verified delta must reconstruct cleanly");
        assert_eq!(reconstructed, new, "reconstructed output must match target byte-for-byte");
        delta
    }

    #[test]
    fn lossless_roundtrip_across_empty_boundary_and_multi_mb_payloads() {
        for cfg in [FastCdcConfig::SMALL_4K, FastCdcConfig::DEFAULT_16K] {
            let sizes = [
                0,
                1,
                cfg.min_size - 1,
                cfg.min_size,
                cfg.avg_size,
                cfg.max_size,
                cfg.max_size + 1,
                2 * 1024 * 1024 + 37,
            ];
            for (idx, &size) in sizes.iter().enumerate() {
                let payload = deterministic_binary(size, 0x0A11_CE00_0000_0000 + idx as u64);

                // Cold transfer (empty base -> full payload).
                let cold = assert_verified_roundtrip(&[], &payload, cfg);
                assert_eq!(cold.stats.reused_bytes + cold.stats.transferred_bytes, size as u64);

                // Identical transfer (payload -> payload): zero bytes transmitted.
                let identical = assert_verified_roundtrip(&payload, &payload, cfg);
                assert_eq!(identical.stats.transferred_bytes, 0);
                assert_eq!(identical.transmitted_chunks.len(), 0);
                if size > 0 {
                    assert_eq!(identical.stats.savings_bps, 10_000);
                }

                // Truncate to empty.
                let emptied = assert_verified_roundtrip(&payload, &[], cfg);
                assert_eq!(emptied.stats.transferred_bytes, 0);
                assert!(emptied.recipe.is_empty());
            }
        }
    }

    #[test]
    fn proof_2mib_single_byte_middle_mutation_transfers_under_5_percent_and_fails_closed() {
        let old = deterministic_binary(TWO_MIB, 0x100A_200B_300C_400D);
        let mut new = old.clone();
        new[TWO_MIB / 2] ^= 0x01;

        let delta = assert_verified_roundtrip(&old, &new, FastCdcConfig::DEFAULT_16K);
        println!(
            "2MiB 1-byte middle mutation: transferred={} / {} bytes ({:.2}%), reused_chunks={}, transferred_chunks={}, savings_bps={}",
            delta.stats.transferred_bytes,
            new.len(),
            (delta.stats.transferred_bytes as f64 * 100.0) / (new.len() as f64),
            delta.stats.reused_chunks,
            delta.stats.transferred_chunks,
            delta.stats.savings_bps,
        );

        assert!(
            delta.stats.transferred_bytes * 20 < TWO_MIB as u64,
            "expected < 5% transfer for 1-byte middle mutation of 2 MiB binary, got {} / {} bytes ({} bps saved)",
            delta.stats.transferred_bytes,
            TWO_MIB,
            delta.stats.savings_bps,
        );
        assert!(delta.stats.savings_bps >= 9_500);
        assert!(
            !delta.transmitted_chunks.is_empty() && delta.transmitted_chunks.len() <= 2,
            "expected 1-2 transmitted chunks, got {}",
            delta.transmitted_chunks.len()
        );

        // Flip 1 bit in a transmitted chunk -> must fail closed on arrival verification.
        let mut corrupted = delta;
        corrupted.transmitted_chunks[0].bytes[0] ^= 0x80;
        let err = reconstruct_and_verify(&old, &corrupted).expect_err("1-bit corruption must fail closed");
        assert!(
            matches!(err, DeltaVerifyError::ChunkDigestMismatch { index: 0, .. }),
            "expected ChunkDigestMismatch at chunk 0, got {err:?}"
        );
    }

    #[test]
    fn proof_2mib_17_byte_insertion_and_deletion_near_start_defeats_fixed_chunking() {
        let old = deterministic_binary(TWO_MIB, 0xDEAD_BEEF_CAFE_BABE);
        let insert_offset = 137usize;
        let shift_payload: [u8; 17] = *b"mantle-fastcdc-17";

        // 17-byte insertion near the start (shifts every downstream byte offset by +17).
        let mut inserted = Vec::with_capacity(old.len() + shift_payload.len());
        inserted.extend_from_slice(&old[..insert_offset]);
        inserted.extend_from_slice(&shift_payload);
        inserted.extend_from_slice(&old[insert_offset..]);

        let insert_delta = assert_verified_roundtrip(&old, &inserted, FastCdcConfig::DEFAULT_16K);
        println!(
            "2MiB +17B start insertion: transferred={} / {} bytes ({:.2}%), reused_chunks={}, transferred_chunks={}, savings_bps={}",
            insert_delta.stats.transferred_bytes,
            inserted.len(),
            (insert_delta.stats.transferred_bytes as f64 * 100.0) / (inserted.len() as f64),
            insert_delta.stats.reused_chunks,
            insert_delta.stats.transferred_chunks,
            insert_delta.stats.savings_bps,
        );
        assert!(
            insert_delta.stats.transferred_bytes * 20 < inserted.len() as u64,
            "expected < 5% transfer after 17-byte start insertion, got {} / {} bytes ({} bps saved)",
            insert_delta.stats.transferred_bytes,
            inserted.len(),
            insert_delta.stats.savings_bps,
        );
        assert!(insert_delta.stats.savings_bps >= 9_500);
        assert!(
            !insert_delta.transmitted_chunks.is_empty() && insert_delta.transmitted_chunks.len() <= 2,
            "expected 1-2 transmitted chunks on 17-byte insertion, got {}",
            insert_delta.transmitted_chunks.len()
        );

        // Flip 1 bit in the last byte of the first transmitted chunk -> fail closed.
        let mut corrupted_insert = insert_delta;
        let last_idx = corrupted_insert.transmitted_chunks[0].bytes.len() - 1;
        corrupted_insert.transmitted_chunks[0].bytes[last_idx] ^= 0x01;
        let err = reconstruct_and_verify(&old, &corrupted_insert).expect_err("corrupted insert delta must fail closed");
        assert!(matches!(err, DeltaVerifyError::ChunkDigestMismatch { index: 0, .. }));

        // 17-byte deletion near the start (shifts every downstream byte offset by -17).
        let mut deleted = Vec::with_capacity(old.len() - shift_payload.len());
        deleted.extend_from_slice(&old[..insert_offset]);
        deleted.extend_from_slice(&old[insert_offset + shift_payload.len()..]);

        let delete_delta = assert_verified_roundtrip(&old, &deleted, FastCdcConfig::DEFAULT_16K);
        println!(
            "2MiB -17B start deletion: transferred={} / {} bytes ({:.2}%), reused_chunks={}, transferred_chunks={}, savings_bps={}",
            delete_delta.stats.transferred_bytes,
            deleted.len(),
            (delete_delta.stats.transferred_bytes as f64 * 100.0) / (deleted.len() as f64),
            delete_delta.stats.reused_chunks,
            delete_delta.stats.transferred_chunks,
            delete_delta.stats.savings_bps,
        );
        assert!(
            delete_delta.stats.transferred_bytes * 20 < deleted.len() as u64,
            "expected < 5% transfer after 17-byte start deletion, got {} / {} bytes ({} bps saved)",
            delete_delta.stats.transferred_bytes,
            deleted.len(),
            delete_delta.stats.savings_bps,
        );
        assert!(delete_delta.stats.savings_bps >= 9_500);
        assert!(
            !delete_delta.transmitted_chunks.is_empty() && delete_delta.transmitted_chunks.len() <= 2,
            "expected 1-2 transmitted chunks on 17-byte deletion, got {}",
            delete_delta.transmitted_chunks.len()
        );

        let mut corrupted_delete = delete_delta;
        corrupted_delete.transmitted_chunks[0].bytes[0] ^= 0x04;
        let err = reconstruct_and_verify(&old, &corrupted_delete).expect_err("corrupted delete delta must fail closed");
        assert!(matches!(err, DeltaVerifyError::ChunkDigestMismatch { index: 0, .. }));
    }

    #[test]
    fn tamper_vectors_all_fail_closed() {
        let old = deterministic_binary(128 * 1024, 0x55AA_55AA_1122_3344);
        let mut new = old.clone();
        new[64 * 1024] ^= 0xFF;
        let delta = chunk_and_diff_bytes(&old, &new, FastCdcConfig::SMALL_4K).expect("valid delta");

        // 1. Corrupt Merkle root.
        let mut bad_merkle = delta.clone();
        bad_merkle.chunk_merkle_root[0] ^= 0x01;
        assert!(matches!(
            reconstruct_and_verify(&old, &bad_merkle),
            Err(DeltaVerifyError::ChunkMerkleRootMismatch { .. })
        ));

        // 2. Corrupt whole-blob root digest.
        let mut bad_root = delta.clone();
        bad_root.expected_root_digest[31] ^= 0x01;
        assert!(matches!(reconstruct_and_verify(&old, &bad_root), Err(DeltaVerifyError::RootDigestMismatch { .. })));

        // 3. Corrupt expected_total_bytes.
        let mut bad_len = delta.clone();
        bad_len.expected_total_bytes = bad_len.expected_total_bytes.saturating_add(1);
        assert!(matches!(reconstruct_and_verify(&old, &bad_len), Err(DeltaVerifyError::TotalLengthMismatch { .. })));

        // 4. Drop transmitted chunk.
        let mut missing_tx = delta.clone();
        missing_tx.transmitted_chunks.clear();
        assert!(matches!(reconstruct_and_verify(&old, &missing_tx), Err(DeltaVerifyError::MissingChunk { .. })));

        // 5. Mutated local base misses reused chunks.
        let wrong_old = deterministic_binary(128 * 1024, 0x9999_8888_7777_6666);
        assert!(matches!(reconstruct_and_verify(&wrong_old, &delta), Err(DeltaVerifyError::MissingChunk { .. })));

        // 6. Invalid FastCdcConfig fails closed on both diff and verify.
        let invalid_cfg = FastCdcConfig {
            min_size: 0,
            avg_size: 4096,
            max_size: 16_384,
        };
        assert_eq!(chunk_and_diff_bytes(&old, &new, invalid_cfg), Err(FastCdcConfigError::ZeroMinSize));
        let mut bad_cfg_delta = delta;
        bad_cfg_delta.config = invalid_cfg;
        assert_eq!(
            reconstruct_and_verify(&old, &bad_cfg_delta),
            Err(DeltaVerifyError::InvalidConfig(FastCdcConfigError::ZeroMinSize))
        );
    }

    #[test]
    fn property_multi_mutation_roundtrip_invariants() {
        let base = deterministic_binary(256 * 1024, 0xF00D_F00D_ABCD_1234);
        let mutation_offsets = [0usize, 17, 1024, 4096, 16_384, 65_537, 199_999, 256 * 1024 - 1];

        for (step, &offset) in mutation_offsets.iter().enumerate() {
            let mut mutated = base.clone();
            mutated[offset] ^= (step as u8).wrapping_add(1);
            let delta = assert_verified_roundtrip(&base, &mutated, FastCdcConfig::SMALL_4K);
            assert!(
                delta.stats.savings_bps >= 9_000,
                "single-byte mutation at offset {offset} should reuse >= 90% of 256 KiB payload (got {} bps)",
                delta.stats.savings_bps
            );
        }

        // Duplicate-chunk dedup within a fresh target payload.
        let block = deterministic_binary(32 * 1024, 0x4242_4242_4242_4242);
        let mut repeated = Vec::with_capacity(block.len() * 4);
        for _ in 0..4 {
            repeated.extend_from_slice(&block);
        }
        let dedup_delta = assert_verified_roundtrip(&[], &repeated, FastCdcConfig::SMALL_4K);
        assert!(
            dedup_delta.stats.reused_chunks > 0,
            "repeated chunks inside a single cold transfer should deduplicate"
        );
        assert!(
            dedup_delta.stats.transferred_bytes < repeated.len() as u64 / 2,
            "4x repeated 32 KiB block should transfer < 50% of bytes, got {} / {}",
            dedup_delta.stats.transferred_bytes,
            repeated.len()
        );
    }
}
