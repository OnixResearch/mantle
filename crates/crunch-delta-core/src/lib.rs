#![no_std]
#![forbid(unsafe_code)]

//! `crunch-delta-core`: compiler-enforced no-std home for extracted delta
//! transfer model, protocol negotiation, FastCDC chunking, and reuse planning
//! logic.
//!
//! `crunch-delta` stays std-facing and owns castore/store/network conversion,
//! manifest probing, and substitution orchestration around this core crate.

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod early_cutoff;
pub mod fastcdc;
mod model;
mod negotiation;
mod planner;

pub use early_cutoff::EARLY_CUTOFF_DIGEST_HEX_BYTES;
pub use early_cutoff::EarlyCutoffDecision;
pub use early_cutoff::EarlyCutoffError;
pub use early_cutoff::EarlyCutoffIndex;
pub use early_cutoff::MAX_EARLY_CUTOFF_MAPPINGS;
pub use early_cutoff::MAX_REBASE_CHAIN_STEPS;
pub use early_cutoff::MAX_STEP_DEPENDENCIES;
pub use early_cutoff::RebaseCutoffPlan;
pub use early_cutoff::RebaseStepInput;
pub use early_cutoff::RebaseStepOutcome;
pub use early_cutoff::format_delta_digest_hex;
pub use early_cutoff::is_canonical_digest_hex;
pub use early_cutoff::parse_delta_digest_hex;
pub use early_cutoff::plan_rebase_early_cutoff;
pub use fastcdc::BASIS_POINTS_SCALE;
pub use fastcdc::ChunkDeltaPlan;
pub use fastcdc::ChunkDeltaStats;
pub use fastcdc::ChunkDeltaStep;
pub use fastcdc::ChunkDigestEntry;
pub use fastcdc::ChunkSpan;
pub use fastcdc::FastCdcConfig;
pub use fastcdc::FastCdcConfigError;
pub use fastcdc::FastCdcMasks;
pub use fastcdc::GEAR_TABLE;
pub use fastcdc::MAX_ALLOWED_CHUNK_SIZE;
pub use fastcdc::MIN_ALLOWED_CHUNK_SIZE;
pub use fastcdc::chunk_bytes;
pub use fastcdc::plan_chunk_delta;
pub use model::ArtifactNode;
pub use model::BlobNode;
pub use model::ChunkProfile;
pub use model::ChunkRef;
pub use model::ClosureFixture;
pub use model::DeltaDigest;
pub use model::DirectoryNode;
pub use model::OutputFixture;
pub use model::ReceiverManifest;
pub use model::TransferPlan;
pub use model::TransferTally;
pub use model::artifact_full_transfer_bytes;
pub use model::blob_chunked_size_bytes;
pub use model::chunk_profile_v1;
pub use model::closure_full_transfer_bytes;
pub use model::output_full_transfer_bytes;
pub use model::validate_blob;
pub use negotiation::ChunkDigestAlgorithmWire;
pub use negotiation::ChunkProfileWire;
pub use negotiation::ChunkingAlgorithmWire;
pub use negotiation::NegotiatedProtocol;
pub use negotiation::NegotiationError;
pub use negotiation::NegotiationOffer;
pub use negotiation::PROTOCOL_VERSION_V1;
pub use negotiation::chunk_profile_wire_v1;
pub use negotiation::negotiate_protocol;
pub use negotiation::validate_chunk_profile_wire;
pub use planner::PlanError;
pub use planner::plan_transfer;
