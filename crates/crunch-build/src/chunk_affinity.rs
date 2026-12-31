#![forbid(unsafe_code)]
//! Pure deterministic chunk-byte affinity remote placement scorer for Mantle builders & Iroh peers.
//!
//! Estimates pipelined completion time for each eligible remote builder using integer-only
//! (`u128` checked/saturating) arithmetic with zero floating-point operations:
//!
//! ```text
//! ship_ms       = ceil(missing_input_bytes * 1000 / upload_bps)
//! run_ms        = ceil(estimated_base_run_ms * 1000 / speed_factor_milli)
//! copy_back_ms  = ceil(estimated_output_compressed_bytes * 1000 / download_bps)
//! total_cost_ms = max(estimated_queue_wait_ms, ship_ms) + run_ms + copy_back_ms
//! ```
//!
//! Tie-breaking is strictly deterministic:
//! `(total_cost_ms ASC, missing_input_bytes ASC, builder_id ASC)`.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

/// Schema identifier for chunk-byte affinity placement evidence.
pub const PLACEMENT_DECISION_SCHEMA: &str = "mantle-chunk-affinity-placement-v1";

const MILLIS_PER_SECOND: u128 = 1_000;
const SPEED_FACTOR_SCALE: u128 = 1_000;
const MAX_IDENTIFIER_BYTES: usize = 4_096;

/// Single content-addressed input chunk and its compressed transfer weight in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ChunkTransferWeight {
    pub digest: [u8; 32],
    pub compressed_bytes: u64,
}

/// Capacity, performance, network, feature, and chunk-presence profile of a remote builder or Iroh
/// peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteBuilderProfile {
    pub builder_id: String,
    pub max_jobs: u32,
    pub active_jobs: u32,
    pub queued_jobs: u32,
    pub estimated_queue_wait_ms: u64,
    pub upload_bps: u64,
    pub download_bps: u64,
    /// Relative execution speed in thousandths (`1000` = 1.0x baseline, `2000` = 2.0x faster).
    pub speed_factor_milli: u32,
    pub supported_features: BTreeSet<String>,
    pub have_chunk_digests: BTreeSet<[u8; 32]>,
}

/// Resource, feature, and input/output transfer demand for a single build goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildPlacementDemand {
    pub goal_key: String,
    pub required_features: BTreeSet<String>,
    pub input_chunks: Vec<ChunkTransferWeight>,
    pub estimated_base_run_ms: u64,
    pub estimated_output_compressed_bytes: u64,
}

/// Reason a remote builder was filtered out as ineligible for a placement demand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IneligibleBuilderReason {
    ZeroCapacity,
    MissingRequiredFeatures { missing_count: u32 },
    ZeroSpeedFactor,
    ZeroUploadBandwidth,
    ZeroDownloadBandwidth,
}

/// Redacted rejection record for an ineligible remote builder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedBuilderEvidence {
    pub builder_id_blake3: String,
    pub reason: IneligibleBuilderReason,
}

/// Detailed deterministic placement score for a single eligible remote builder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuilderPlacementScore {
    pub builder_id: String,
    pub builder_id_blake3: String,
    pub total_input_bytes: u64,
    pub cached_input_bytes: u64,
    pub missing_input_bytes: u64,
    pub cached_chunk_count: u32,
    pub total_chunk_count: u32,
    pub estimated_queue_wait_ms: u64,
    pub ship_ms: u64,
    pub pipelined_wait_and_ship_ms: u64,
    pub run_ms: u64,
    pub copy_back_ms: u64,
    pub total_cost_ms: u64,
}

/// Redacted, deterministic placement decision evidence suitable for structured logs and receipts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementDecisionEvidence {
    pub schema: String,
    pub goal_key_blake3: String,
    pub selected_builder_id_blake3: String,
    pub selected_total_cost_ms: u64,
    pub selected_missing_input_bytes: u64,
    pub runner_up_builder_id_blake3: Option<String>,
    pub runner_up_total_cost_ms: Option<u64>,
    pub eligible_builder_count: u32,
    pub rejected_builder_count: u32,
    pub total_input_bytes: u64,
    pub decision_digest_blake3: String,
}

/// Full placement decision including ranked eligible builders and redacted decision evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementDecision {
    pub schema: String,
    pub selected_builder_id: String,
    pub ranked: Vec<BuilderPlacementScore>,
    pub rejected: Vec<RejectedBuilderEvidence>,
    pub evidence: PlacementDecisionEvidence,
}

/// Errors returned by [`score_builder_placement`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlacementError {
    #[error("invalid placement demand: {reason}")]
    InvalidDemand { reason: &'static str },
    #[error("invalid builder profile (blake3:{builder_id_blake3}): {reason}")]
    InvalidBuilderProfile {
        builder_id_blake3: String,
        reason: &'static str,
    },
    #[error("duplicate builder identity blake3:{builder_id_blake3}")]
    DuplicateBuilder { builder_id_blake3: String },
    #[error("no remote builders configured")]
    NoBuildersAvailable,
    #[error("no eligible builder among {total_builders} candidates")]
    NoEligibleBuilder {
        total_builders: u32,
        rejected: Vec<RejectedBuilderEvidence>,
    },
}

/// Scores and ranks all eligible remote builders for `demand` using chunk-byte affinity
/// and ekabuild's pipelined `max(estimated_queue_wait_ms, ship_ms) + run_ms + copy_back_ms` model.
pub fn score_builder_placement(
    demand: &BuildPlacementDemand,
    builders: &[RemoteBuilderProfile],
) -> Result<PlacementDecision, PlacementError> {
    validate_identifier(&demand.goal_key).map_err(|reason| PlacementError::InvalidDemand { reason })?;
    if builders.is_empty() {
        return Err(PlacementError::NoBuildersAvailable);
    }

    let unique_chunks = deduplicate_input_chunks(&demand.input_chunks)?;
    let total_chunk_count = u32::try_from(unique_chunks.len()).unwrap_or(u32::MAX);
    let total_input_bytes_u128: u128 =
        unique_chunks.values().fold(0_u128, |acc, bytes| acc.saturating_add(u128::from(*bytes)));
    let total_input_bytes = clamp_u128_to_u64(total_input_bytes_u128);

    let mut seen_builders = BTreeSet::new();
    let mut ranked = Vec::with_capacity(builders.len());
    let mut rejected = Vec::new();

    for builder in builders {
        let builder_id_blake3 = identity_blake3(&builder.builder_id);
        validate_identifier(&builder.builder_id).map_err(|reason| PlacementError::InvalidBuilderProfile {
            builder_id_blake3: builder_id_blake3.clone(),
            reason,
        })?;
        if !seen_builders.insert(builder.builder_id.as_str()) {
            return Err(PlacementError::DuplicateBuilder { builder_id_blake3 });
        }

        if builder.max_jobs == 0 {
            rejected.push(RejectedBuilderEvidence {
                builder_id_blake3,
                reason: IneligibleBuilderReason::ZeroCapacity,
            });
            continue;
        }

        let missing_feature_count = demand
            .required_features
            .iter()
            .filter(|feature| !builder.supported_features.contains(*feature))
            .count();
        if missing_feature_count > 0 {
            rejected.push(RejectedBuilderEvidence {
                builder_id_blake3,
                reason: IneligibleBuilderReason::MissingRequiredFeatures {
                    missing_count: u32::try_from(missing_feature_count).unwrap_or(u32::MAX),
                },
            });
            continue;
        }

        if builder.speed_factor_milli == 0 && demand.estimated_base_run_ms > 0 {
            rejected.push(RejectedBuilderEvidence {
                builder_id_blake3,
                reason: IneligibleBuilderReason::ZeroSpeedFactor,
            });
            continue;
        }

        let mut cached_input_bytes_u128 = 0_u128;
        let mut cached_chunk_count = 0_u32;
        for (digest, bytes) in &unique_chunks {
            if builder.have_chunk_digests.contains(digest) {
                cached_input_bytes_u128 = cached_input_bytes_u128.saturating_add(u128::from(*bytes));
                cached_chunk_count = cached_chunk_count.saturating_add(1);
            }
        }
        let missing_input_bytes_u128 = total_input_bytes_u128.saturating_sub(cached_input_bytes_u128);

        if missing_input_bytes_u128 > 0 && builder.upload_bps == 0 {
            rejected.push(RejectedBuilderEvidence {
                builder_id_blake3,
                reason: IneligibleBuilderReason::ZeroUploadBandwidth,
            });
            continue;
        }

        if demand.estimated_output_compressed_bytes > 0 && builder.download_bps == 0 {
            rejected.push(RejectedBuilderEvidence {
                builder_id_blake3,
                reason: IneligibleBuilderReason::ZeroDownloadBandwidth,
            });
            continue;
        }

        let ship_ms_u128 = ceil_scaled_div(missing_input_bytes_u128, MILLIS_PER_SECOND, u128::from(builder.upload_bps));
        let run_ms_u128 = ceil_scaled_div(
            u128::from(demand.estimated_base_run_ms),
            SPEED_FACTOR_SCALE,
            u128::from(builder.speed_factor_milli),
        );
        let copy_back_ms_u128 = ceil_scaled_div(
            u128::from(demand.estimated_output_compressed_bytes),
            MILLIS_PER_SECOND,
            u128::from(builder.download_bps),
        );

        let pipelined_wait_and_ship_u128 = u128::from(builder.estimated_queue_wait_ms).max(ship_ms_u128);
        let total_cost_u128 =
            pipelined_wait_and_ship_u128.saturating_add(run_ms_u128).saturating_add(copy_back_ms_u128);

        ranked.push(BuilderPlacementScore {
            builder_id: builder.builder_id.clone(),
            builder_id_blake3,
            total_input_bytes,
            cached_input_bytes: clamp_u128_to_u64(cached_input_bytes_u128),
            missing_input_bytes: clamp_u128_to_u64(missing_input_bytes_u128),
            cached_chunk_count,
            total_chunk_count,
            estimated_queue_wait_ms: builder.estimated_queue_wait_ms,
            ship_ms: clamp_u128_to_u64(ship_ms_u128),
            pipelined_wait_and_ship_ms: clamp_u128_to_u64(pipelined_wait_and_ship_u128),
            run_ms: clamp_u128_to_u64(run_ms_u128),
            copy_back_ms: clamp_u128_to_u64(copy_back_ms_u128),
            total_cost_ms: clamp_u128_to_u64(total_cost_u128),
        });
    }

    rejected.sort_by(|left, right| {
        left.builder_id_blake3.cmp(&right.builder_id_blake3).then_with(|| left.reason.cmp(&right.reason))
    });

    if ranked.is_empty() {
        return Err(PlacementError::NoEligibleBuilder {
            total_builders: u32::try_from(builders.len()).unwrap_or(u32::MAX),
            rejected,
        });
    }

    ranked.sort_by(compare_builder_scores);

    let selected = &ranked[0];
    let runner_up = ranked.get(1);
    let goal_key_blake3 = identity_blake3(&demand.goal_key);
    let decision_digest_blake3 = compute_redacted_decision_digest(&goal_key_blake3, &ranked, &rejected);

    let evidence = PlacementDecisionEvidence {
        schema: PLACEMENT_DECISION_SCHEMA.to_string(),
        goal_key_blake3,
        selected_builder_id_blake3: selected.builder_id_blake3.clone(),
        selected_total_cost_ms: selected.total_cost_ms,
        selected_missing_input_bytes: selected.missing_input_bytes,
        runner_up_builder_id_blake3: runner_up.map(|score| score.builder_id_blake3.clone()),
        runner_up_total_cost_ms: runner_up.map(|score| score.total_cost_ms),
        eligible_builder_count: u32::try_from(ranked.len()).unwrap_or(u32::MAX),
        rejected_builder_count: u32::try_from(rejected.len()).unwrap_or(u32::MAX),
        total_input_bytes,
        decision_digest_blake3,
    };

    Ok(PlacementDecision {
        schema: PLACEMENT_DECISION_SCHEMA.to_string(),
        selected_builder_id: selected.builder_id.clone(),
        ranked,
        rejected,
        evidence,
    })
}

fn compare_builder_scores(left: &BuilderPlacementScore, right: &BuilderPlacementScore) -> Ordering {
    left.total_cost_ms
        .cmp(&right.total_cost_ms)
        .then_with(|| left.missing_input_bytes.cmp(&right.missing_input_bytes))
        .then_with(|| left.builder_id.cmp(&right.builder_id))
}

fn deduplicate_input_chunks(chunks: &[ChunkTransferWeight]) -> Result<BTreeMap<[u8; 32], u64>, PlacementError> {
    let mut unique = BTreeMap::new();
    for chunk in chunks {
        if let Some(existing_bytes) = unique.insert(chunk.digest, chunk.compressed_bytes)
            && existing_bytes != chunk.compressed_bytes
        {
            return Err(PlacementError::InvalidDemand {
                reason: "duplicate input chunk digest carries conflicting compressed_bytes",
            });
        }
    }
    Ok(unique)
}

fn ceil_scaled_div(value: u128, scale: u128, divisor: u128) -> u128 {
    if value == 0 {
        return 0;
    }
    debug_assert!(divisor > 0);
    let scaled = value.saturating_mul(scale);
    scaled.div_ceil(divisor)
}

fn clamp_u128_to_u64(value: u128) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn validate_identifier(value: &str) -> Result<(), &'static str> {
    if value.is_empty() {
        return Err("identifier must not be empty");
    }
    if value.len() > MAX_IDENTIFIER_BYTES {
        return Err("identifier exceeds maximum length");
    }
    if value.chars().any(char::is_control) {
        return Err("identifier contains a control character");
    }
    Ok(())
}

fn identity_blake3(value: &str) -> String {
    blake3::hash(value.as_bytes()).to_hex().to_string()
}

fn compute_redacted_decision_digest(
    goal_key_blake3: &str,
    ranked: &[BuilderPlacementScore],
    rejected: &[RejectedBuilderEvidence],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(PLACEMENT_DECISION_SCHEMA.as_bytes());
    hasher.update(&[0]);
    hasher.update(goal_key_blake3.as_bytes());
    hasher.update(&(ranked.len() as u64).to_le_bytes());
    for score in ranked {
        hasher.update(score.builder_id_blake3.as_bytes());
        hasher.update(&score.total_cost_ms.to_le_bytes());
        hasher.update(&score.missing_input_bytes.to_le_bytes());
        hasher.update(&score.pipelined_wait_and_ship_ms.to_le_bytes());
        hasher.update(&score.run_ms.to_le_bytes());
        hasher.update(&score.copy_back_ms.to_le_bytes());
    }
    hasher.update(&(rejected.len() as u64).to_le_bytes());
    for rej in rejected {
        hasher.update(rej.builder_id_blake3.as_bytes());
        let tag = match rej.reason {
            IneligibleBuilderReason::ZeroCapacity => 1_u8,
            IneligibleBuilderReason::MissingRequiredFeatures { .. } => 2_u8,
            IneligibleBuilderReason::ZeroSpeedFactor => 3_u8,
            IneligibleBuilderReason::ZeroUploadBandwidth => 4_u8,
            IneligibleBuilderReason::ZeroDownloadBandwidth => 5_u8,
        };
        hasher.update(&[tag]);
    }
    hasher.finalize().to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(seed: u8, bytes: u64) -> ChunkTransferWeight {
        ChunkTransferWeight {
            digest: [seed; 32],
            compressed_bytes: bytes,
        }
    }

    fn builder(id: &str) -> RemoteBuilderProfile {
        RemoteBuilderProfile {
            builder_id: id.to_string(),
            max_jobs: 4,
            active_jobs: 0,
            queued_jobs: 0,
            estimated_queue_wait_ms: 0,
            upload_bps: 1_000_000,
            download_bps: 1_000_000,
            speed_factor_milli: 1_000,
            supported_features: BTreeSet::from(["kvm".to_string()]),
            have_chunk_digests: BTreeSet::new(),
        }
    }

    #[test]
    fn ceiling_arithmetic_handles_zero_and_fractional_milliseconds() {
        let demand = BuildPlacementDemand {
            goal_key: "drv:ceil-test".to_string(),
            required_features: BTreeSet::new(),
            input_chunks: vec![chunk(1, 1)],
            estimated_base_run_ms: 10,
            estimated_output_compressed_bytes: 1,
        };
        let mut b = builder("b1");
        b.upload_bps = 10_000;
        b.download_bps = 10_000;
        b.speed_factor_milli = 3_000;
        b.estimated_queue_wait_ms = 0;

        let decision = score_builder_placement(&demand, &[b]).unwrap();
        let score = &decision.ranked[0];
        // ceil(1 * 1000 / 10_000) = 1
        assert_eq!(score.ship_ms, 1);
        // ceil(10 * 1000 / 3_000) = 4
        assert_eq!(score.run_ms, 4);
        // ceil(1 * 1000 / 10_000) = 1
        assert_eq!(score.copy_back_ms, 1);
        assert_eq!(score.total_cost_ms, 6);
    }

    #[test]
    fn deduplicates_identical_chunks_and_rejects_conflicting_sizes() {
        let ok_demand = BuildPlacementDemand {
            goal_key: "drv:dedup".to_string(),
            required_features: BTreeSet::new(),
            input_chunks: vec![chunk(7, 5_000), chunk(7, 5_000)],
            estimated_base_run_ms: 100,
            estimated_output_compressed_bytes: 0,
        };
        let decision = score_builder_placement(&ok_demand, &[builder("b1")]).unwrap();
        assert_eq!(decision.ranked[0].total_input_bytes, 5_000);
        assert_eq!(decision.ranked[0].total_chunk_count, 1);

        let bad_demand = BuildPlacementDemand {
            goal_key: "drv:conflict".to_string(),
            required_features: BTreeSet::new(),
            input_chunks: vec![chunk(7, 5_000), chunk(7, 6_000)],
            estimated_base_run_ms: 100,
            estimated_output_compressed_bytes: 0,
        };
        assert!(matches!(
            score_builder_placement(&bad_demand, &[builder("b1")]),
            Err(PlacementError::InvalidDemand { .. })
        ));
    }

    #[test]
    fn rejects_zero_capacity_and_duplicate_builders() {
        let demand = BuildPlacementDemand {
            goal_key: "drv:cap".to_string(),
            required_features: BTreeSet::new(),
            input_chunks: vec![],
            estimated_base_run_ms: 100,
            estimated_output_compressed_bytes: 0,
        };
        let mut zero = builder("zero");
        zero.max_jobs = 0;
        let err = score_builder_placement(&demand, &[zero]).unwrap_err();
        assert!(matches!(err, PlacementError::NoEligibleBuilder { total_builders: 1, .. }));

        let dup_err = score_builder_placement(&demand, &[builder("dup"), builder("dup")]).unwrap_err();
        assert!(matches!(dup_err, PlacementError::DuplicateBuilder { .. }));
    }
}
