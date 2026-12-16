#![no_std]
#![forbid(unsafe_code)]

//! `crunch-attestation-core`: compiler-enforced no-std home for extracted
//! attestation functional-core logic.
//!
//! This first wave owns foundational attestation data types plus digest and
//! schema/version validation. Std-facing filesystem discovery and higher-level
//! adapter ergonomics stay in `crunch-attestation`.

extern crate alloc;

mod canonical;
pub mod commit_derivation;
mod digest;
mod error;
mod policy;
pub mod quorum;
mod release;
mod schema;
mod version;

pub use canonical::artifact_attestation_canonical_bytes;
pub use canonical::artifact_attestation_canonical_digest;
pub use canonical::canonical_artifact_attestation;
pub use canonical::canonical_closure_attestation;
pub use canonical::canonical_project_attestation;
pub use canonical::closure_attestation_canonical_bytes;
pub use canonical::closure_attestation_canonical_digest;
pub use canonical::project_attestation_canonical_bytes;
pub use canonical::project_attestation_canonical_digest;
pub use commit_derivation::COMMIT_DERIVATION_BLAKE3_HEX_LEN;
pub use commit_derivation::COMMIT_DERIVATION_RECEIPT_DOMAIN_V1;
pub use commit_derivation::COMMIT_DERIVATION_RECEIPT_SCHEMA_V1;
pub use commit_derivation::CommitDerivationMode;
pub use commit_derivation::CommitDerivationReceiptError;
pub use commit_derivation::CommitDerivationReceiptInput;
pub use commit_derivation::CommitDerivationReceiptV1;
pub use commit_derivation::commit_derivation_receipt_canonical_bytes;
pub use commit_derivation::commit_derivation_receipt_canonical_digest;
pub use commit_derivation::emit_commit_derivation_receipt;
pub use commit_derivation::is_canonical_blake3_hex;
pub use commit_derivation::verify_commit_derivation_receipt;
pub use commit_derivation::verify_commit_derivation_replay;
pub use digest::AttestationDigest;
pub use error::Error;
pub use policy::POLICY_PROFILE_MAX_WITNESS_COUNT;
pub use policy::PolicyEvaluation;
pub use policy::PolicyEvaluationInput;
pub use policy::PolicyFailureReason;
pub use policy::RELEASE_POLICY_SCHEMA;
pub use policy::RELEASE_REVOCATIONS_SCHEMA;
pub use policy::ReleasePolicy;
pub use policy::ReleasePolicyProfile;
pub use policy::ReleasePolicyProfileInput;
pub use policy::ReleaseRevocations;
pub use policy::ValidatedWitness;
pub use policy::build_release_policy_profile;
pub use policy::evaluate_policy;
pub use quorum::BLAKE3_DIGEST_LEN;
pub use quorum::BuilderBuildReceipt;
pub use quorum::BuilderId;
pub use quorum::DigestBytes;
pub use quorum::ED25519_PUBLIC_KEY_LEN;
pub use quorum::ED25519_SIGNATURE_LEN;
pub use quorum::HostId;
pub use quorum::MAX_QUORUM_BUILDERS;
pub use quorum::MAX_QUORUM_ID_BYTES;
pub use quorum::MAX_QUORUM_RECEIPTS;
pub use quorum::PublicKeyBytes;
pub use quorum::QUORUM_RECEIPT_SIGNING_DOMAIN;
pub use quorum::QuorumError;
pub use quorum::QuorumPolicy;
pub use quorum::QuorumPromotionDecision;
pub use quorum::ReceiptSigningFields;
pub use quorum::SignatureBytes;
pub use quorum::canonical_receipt_signing_bytes;
pub use quorum::canonical_receipt_signing_bytes_for_fields;
pub use quorum::evaluate_quorum;
pub use release::AgreementWitnessClassification;
pub use release::BinaryDigest;
pub use release::BinaryDigestMatchInput;
pub use release::DetachedSignature;
pub use release::FinalClass;
pub use release::INDEPENDENT_AGREEMENT_REPORT_SCHEMA;
pub use release::IndependentAgreementReport;
pub use release::IndependentAgreementReportInit;
pub use release::IndependentAgreementStatus;
pub use release::PolicyStatus;
pub use release::RELEASE_ATTESTATION_SCHEMA;
pub use release::RebuildEnvironmentSummary;
pub use release::ReleaseAttestation;
pub use release::ReleaseAttestationInit;
pub use release::SignatureSuite;
pub use release::TechnicalClass;
pub use release::TrustTier;
pub use release::WITNESS_ATTESTATION_SCHEMA;
pub use release::WITNESS_SOURCE_ACQUISITION_MODE_NOT_RECORDED;
pub use release::WITNESS_SOURCE_ACQUISITION_MODE_UNSPECIFIED;
pub use release::WitnessAttestation;
pub use release::WitnessClassificationReason;
pub use release::Workflow;
pub use release::binary_digests_match;
pub use release::canonical_independent_agreement_report;
pub use release::canonical_release_attestation;
pub use release::canonical_witness_attestation;
pub use release::encode_detached_signature;
pub use release::independent_agreement_report_canonical_bytes;
pub use release::independent_agreement_report_canonical_digest;
pub use release::parse_detached_signature;
pub use release::release_attestation_canonical_bytes;
pub use release::release_attestation_canonical_digest;
pub use release::witness_attestation_canonical_bytes;
pub use release::witness_attestation_canonical_digest;
pub use schema::ArtifactAttestation;
pub use schema::ArtifactFacts;
pub use schema::ArtifactReference;
pub use schema::Claims;
pub use schema::ClosureAttestation;
pub use schema::ClosureFacts;
pub use schema::ClosureSemantics;
pub use schema::Edge;
pub use schema::EdgeKind;
pub use schema::Node;
pub use schema::NodeKind;
pub use schema::ProjectAttestation;
pub use schema::ProjectFacts;
pub use version::SchemaVersion;
