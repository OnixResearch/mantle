// machine-artifact-public: receipt.bundle-report
// machine-artifact-public: receipt.verify-report
// machine-artifact-public: receipt.import-report
// machine-artifact-public: receipt.bundle-artifacts
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use futures::StreamExt;
use mantle_application_contract::ApplicationOutcome;
use mantle_application_contract::CommandFamily;
use mantle_application_contract::EffectId;
use mantle_application_contract::EffectKind;
use mantle_application_contract::EffectMeasure;
use mantle_application_contract::EffectOutput;
use mantle_application_contract::EffectPlan;
use mantle_application_contract::EffectSpec;
use mantle_application_contract::ExpectedOutput;
use mantle_application_contract::Observation;
use mantle_application_contract::ObservationStatus;
use mantle_application_contract::classify_observations;
use mantle_application_contract::plan_effects;
use serde::Deserialize;
use serde::Serialize;
use snix_store::path_info::PathInfo;
use snix_store::pathinfoservice::PathInfoService;
use snix_store::pathinfoservice::RedbPathInfoService;
use snix_store::pathinfoservice::RedbPathInfoServiceConfig;

use crate::errors::RunError;

pub const RECEIPT_BUNDLE_FORMAT: &str = "mantle-build-receipt-bundle-v1";
pub const RECEIPT_BUNDLE_VERSION: u32 = 1;
pub const RECEIPT_BUNDLE_NON_CLAIM: &str =
    "receipt bundle evidence proves only matched receipt, attestation, graph, and trust-basis facts";
pub const MAX_RECEIPT_RECORDS: usize = 65_536;
pub const MAX_RECEIPT_FIELD_BYTES: usize = 4_096;
pub const MAX_RECEIPT_METADATA_ENTRIES: usize = 128;
pub const MAX_RECEIPT_METADATA_BYTES: usize = 65_536;
pub const MAX_RECEIPT_EMBEDDED_SIDECAR_BYTES: usize = 16_384;

const RECORD_SPEC_SEPARATOR: char = ':';
const SEMANTIC_EDGE_SEPARATOR: &str = "->";
#[cfg(test)]
const TRUST_WINDOW_START_UNIX_S: u64 = 0;
const RECEIPT_STATE_DIR: &str = "receipt-bundles";
const RECEIPT_RECORDS_DIR: &str = "records";
const SOURCE_STATE_DIR: &str = "source-bundles";
const SOURCE_RECORDS_DIR: &str = "records";
const PATHINFO_DB_FILE: &str = "pathinfo.redb";
const SEMANTIC_GRAPH_FILE: &str = "semantic-graph.json";
const TEMP_FILE_EXTENSION: &str = "tmp";
const BLAKE3_DIGEST_PREFIX: &str = "blake3:";
const SHA256_DIGEST_PREFIX: &str = "sha256:";
const DIGEST_HEX_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReceiptRecordKind {
    SourceRef,
    ActionRef,
    SandboxReport,
    NetworkPolicy,
    ReferenceScan,
    OutputRef,
    ArtifactAttestation,
    ClosureAttestation,
    SemanticGraphEdge,
    TrustBasis,
    Signature,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClaimStrengthRequest {
    Diagnostic,
    StrongActionCorrectness,
    ReleaseFacing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptRecord {
    pub kind: ReceiptRecordKind,
    pub identity: String,
    pub digest: String,
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustSnapshot {
    pub policy_hash: String,
    pub public_key_digests: Vec<String>,
    pub revocation_ref: Option<String>,
    pub valid_after_unix_s: u64,
    pub valid_before_unix_s: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptBundle {
    pub format: String,
    pub version: u32,
    pub store_prefix: String,
    pub claim_strength: ClaimStrengthRequest,
    pub trust_snapshot: TrustSnapshot,
    pub records: Vec<ReceiptRecord>,
    pub bundle_blake3: String,
    pub non_claim: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReceiptRecordSummary {
    pub kind: ReceiptRecordKind,
    pub identity: String,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReceiptBundleReport {
    pub format: &'static str,
    pub store_prefix: String,
    pub claim_strength: ClaimStrengthRequest,
    pub evidence_complete: bool,
    pub missing_evidence: Vec<ReceiptRecordKind>,
    pub output_identities: Vec<String>,
    pub records: Vec<ReceiptRecordSummary>,
    pub record_count: u32,
    pub bundle_blake3: String,
    pub non_claim: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReceiptOutputMatch {
    pub identity: String,
    pub record_digest: String,
    pub local_digest: String,
    pub nar_sha256: String,
    pub nar_size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReceiptSourceMatch {
    pub identity: String,
    pub record_digest: String,
    pub source_blake3: String,
    pub payload_bytes: u64,
    pub file_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReceiptVerifyReport {
    pub format: &'static str,
    pub store_prefix: String,
    pub policy_hash: String,
    pub expected_policy_hash: String,
    pub policy_hash_matched: bool,
    pub valid_at_unix_s: u64,
    pub trust_window_valid: bool,
    pub public_key_digests: Vec<String>,
    pub revocation_ref: Option<String>,
    pub bundle_blake3: String,
    pub evidence_complete: bool,
    pub missing_evidence: Vec<ReceiptRecordKind>,
    pub output_matches: Vec<ReceiptOutputMatch>,
    pub source_matches: Vec<ReceiptSourceMatch>,
    pub signature_matches: Vec<ReceiptSignatureMatch>,
    pub non_claim: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReceiptSignatureMatch {
    pub identity: String,
    pub trusted_signature_count: u32,
    pub total_signature_count: u32,
    pub trusted_public_key_digests: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReceiptImportReport {
    pub imported: bool,
    pub idempotent: bool,
    pub bundle_imported: bool,
    pub graph_imported: bool,
    pub graph_nodes_imported: u32,
    pub graph_edges_imported: u32,
    pub attestation_sidecars_imported: u32,
    pub bundle_blake3: String,
    pub non_claim: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustVerificationContext {
    pub expected_policy_hash: String,
    pub valid_at_unix_s: u64,
    pub expected_revocation_ref: Option<String>,
    pub revoked_public_key_digests: BTreeSet<String>,
    pub trusted_public_keys: Vec<nix_compat::narinfo::VerifyingKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptRecordSpec {
    pub kind: ReceiptRecordKind,
    pub identity: String,
    pub digest: String,
}

impl std::str::FromStr for ReceiptRecordKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "source-ref" => Ok(Self::SourceRef),
            "action-ref" => Ok(Self::ActionRef),
            "sandbox-report" => Ok(Self::SandboxReport),
            "network-policy" => Ok(Self::NetworkPolicy),
            "reference-scan" => Ok(Self::ReferenceScan),
            "output-ref" => Ok(Self::OutputRef),
            "artifact-attestation" => Ok(Self::ArtifactAttestation),
            "closure-attestation" => Ok(Self::ClosureAttestation),
            "semantic-graph-edge" => Ok(Self::SemanticGraphEdge),
            "trust-basis" => Ok(Self::TrustBasis),
            "signature" => Ok(Self::Signature),
            other => Err(format!("unsupported receipt record kind '{other}'")),
        }
    }
}

pub fn parse_receipt_record_spec(raw: &str) -> Result<ReceiptRecordSpec, RunError> {
    let parts = raw.splitn(3, RECORD_SPEC_SEPARATOR).collect::<Vec<_>>();
    if parts.len() != 3 {
        return Err(RunError::Internal(format!("receipt record spec must be kind:identity:digest, got '{raw}'")));
    }
    let kind = parts[0].parse::<ReceiptRecordKind>().map_err(RunError::Internal)?;
    validate_field("identity", parts[1])?;
    validate_digest(parts[2])?;
    Ok(ReceiptRecordSpec {
        kind,
        identity: parts[1].to_string(),
        digest: parts[2].to_string(),
    })
}

#[cfg(test)]
pub fn build_receipt_bundle(
    specs: &[ReceiptRecordSpec],
    store_prefix: &str,
    policy_hash: impl AsRef<str>,
    claim_strength: ClaimStrengthRequest,
) -> Result<ReceiptBundle, RunError> {
    let records = specs.iter().map(record_from_spec).collect::<Vec<_>>();
    build_receipt_bundle_from_records(records, store_prefix, policy_hash, claim_strength)
}

pub fn build_receipt_bundle_from_records(
    records: Vec<ReceiptRecord>,
    store_prefix: &str,
    policy_hash: impl AsRef<str>,
    claim_strength: ClaimStrengthRequest,
) -> Result<ReceiptBundle, RunError> {
    let policy_hash = policy_hash.as_ref();
    if records.is_empty() {
        return Err(RunError::Internal("receipt bundle requires at least one evidence record".to_string()));
    }
    if records.len() > MAX_RECEIPT_RECORDS {
        return Err(RunError::Internal(format!("receipt record count exceeds {MAX_RECEIPT_RECORDS}")));
    }
    validate_field("policy_hash", policy_hash)?;
    if !store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!("store prefix must be absolute: {store_prefix}")));
    }
    let records = normalize_receipt_records(records)?;
    let mut bundle = ReceiptBundle {
        format: RECEIPT_BUNDLE_FORMAT.to_string(),
        version: RECEIPT_BUNDLE_VERSION,
        store_prefix: store_prefix.to_string(),
        claim_strength,
        trust_snapshot: TrustSnapshot {
            policy_hash: policy_hash.to_string(),
            public_key_digests: Vec::new(),
            revocation_ref: None,
            valid_after_unix_s: 0,
            valid_before_unix_s: u64::MAX,
        },
        records,
        bundle_blake3: String::new(),
        non_claim: RECEIPT_BUNDLE_NON_CLAIM.to_string(),
    };
    bundle.bundle_blake3 = digest_bundle_without_digest(&bundle)?;
    debug_assert!(!bundle.records.is_empty());
    debug_assert!(!bundle.bundle_blake3.is_empty());
    Ok(bundle)
}

pub fn validate_receipt_bundle(bundle: &ReceiptBundle) -> Result<ReceiptBundleReport, RunError> {
    if bundle.format != RECEIPT_BUNDLE_FORMAT {
        return Err(RunError::Internal(format!("unsupported receipt bundle format {}", bundle.format)));
    }
    if bundle.version != RECEIPT_BUNDLE_VERSION {
        return Err(RunError::Internal(format!("unsupported receipt bundle version {}", bundle.version)));
    }
    if !bundle.store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!(
            "receipt bundle store prefix is not absolute: {}",
            bundle.store_prefix
        )));
    }
    validate_trust_snapshot_shape(&bundle.trust_snapshot)?;
    reject_duplicate_records(&bundle.records)?;
    let expected = digest_bundle_without_digest(bundle)?;
    if expected != bundle.bundle_blake3 {
        return Err(RunError::Internal("receipt bundle digest mismatch".to_string()));
    }
    let missing_evidence = classify_missing_evidence(bundle);
    let validation = ReceiptBundleReport {
        format: RECEIPT_BUNDLE_FORMAT,
        store_prefix: bundle.store_prefix.clone(),
        claim_strength: bundle.claim_strength.clone(),
        evidence_complete: missing_evidence.is_empty(),
        missing_evidence,
        output_identities: output_identities(bundle),
        records: bundle.records.iter().map(record_summary).collect(),
        record_count: checked_u32(bundle.records.len(), "receipt record count")?,
        bundle_blake3: bundle.bundle_blake3.clone(),
        non_claim: RECEIPT_BUNDLE_NON_CLAIM,
    };
    debug_assert_eq!(usize::try_from(validation.record_count), Ok(bundle.records.len()));
    debug_assert_eq!(validation.evidence_complete, validation.missing_evidence.is_empty());
    Ok(validation)
}

pub fn write_receipt_bundle(path: &Path, bundle: &ReceiptBundle) -> Result<(), RunError> {
    validate_receipt_bundle(bundle)?;
    let rendered = serde_json::to_string_pretty(bundle)
        .map_err(|err| RunError::Internal(format!("serializing receipt bundle: {err}")))?;
    fs::write(path, format!("{rendered}\n"))
        .map_err(|err| RunError::Internal(format!("writing receipt bundle {}: {err}", path.display())))
}

pub fn read_receipt_bundle(path: &Path) -> Result<ReceiptBundle, RunError> {
    let bytes = fs::read(path)
        .map_err(|err| RunError::Internal(format!("reading receipt bundle {}: {err}", path.display())))?;
    let bundle = serde_json::from_slice::<ReceiptBundle>(&bytes)
        .map_err(|err| RunError::Internal(format!("parsing receipt bundle {}: {err}", path.display())))?;
    validate_receipt_bundle(&bundle)?;
    Ok(bundle)
}

#[cfg(test)]
pub fn verify_receipt_bundle_against_state(
    bundle: &ReceiptBundle,
    state_dir: &Path,
    store_prefix: &str,
    expected_policy_hash: impl AsRef<str>,
    outputs: &[String],
) -> Result<ReceiptVerifyReport, RunError> {
    let context = TrustVerificationContext::new(
        expected_policy_hash.as_ref().to_string(),
        TRUST_WINDOW_START_UNIX_S,
        None,
        Vec::new(),
    );
    verify_receipt_bundle_against_state_with_context(bundle, state_dir, store_prefix, &context, outputs)
}

pub fn verify_receipt_bundle_against_state_with_context(
    bundle: &ReceiptBundle,
    state_dir: &Path,
    store_prefix: &str,
    context: &TrustVerificationContext,
    outputs: &[String],
) -> Result<ReceiptVerifyReport, RunError> {
    verify_receipt_bundle_against_output_records(ReceiptVerificationRequest {
        bundle,
        store_prefix,
        context,
        outputs,
        output_records: local_output_records_for_outputs(state_dir, store_prefix, outputs)?,
        source_records: read_source_records_by_identity(state_dir)?,
    })
}

#[cfg(test)]
pub fn verify_receipt_bundle_against_archive_report(
    bundle: &ReceiptBundle,
    archive: &crunch_store::ArchiveListReport,
    store_prefix: &str,
    context: &TrustVerificationContext,
    outputs: &[String],
) -> Result<ReceiptVerifyReport, RunError> {
    verify_receipt_bundle_against_output_records(ReceiptVerificationRequest {
        bundle,
        store_prefix,
        context,
        outputs,
        output_records: archive_output_records_for_outputs(archive, store_prefix, outputs)?,
        source_records: BTreeMap::new(),
    })
}

pub(crate) struct ArchiveAndSourcesVerificationRequest<'a> {
    pub(crate) bundle: &'a ReceiptBundle,
    pub(crate) archive: &'a crunch_store::ArchiveListReport,
    pub(crate) sources: &'a crate::source_bundle::SourceBundleManifest,
    pub(crate) store_prefix: &'a str,
    pub(crate) context: &'a TrustVerificationContext,
    pub(crate) outputs: &'a [String],
}

pub(crate) fn verify_receipt_bundle_against_archive_and_sources(
    request: ArchiveAndSourcesVerificationRequest<'_>,
) -> Result<ReceiptVerifyReport, RunError> {
    let ArchiveAndSourcesVerificationRequest {
        bundle,
        archive,
        sources,
        store_prefix,
        context,
        outputs,
    } = request;
    if sources.store_prefix != store_prefix {
        return Err(RunError::Internal("receipt source bundle store prefix mismatch".to_string()));
    }
    crate::source_bundle::plan_report(sources)?;
    verify_receipt_bundle_against_output_records(ReceiptVerificationRequest {
        bundle,
        store_prefix,
        context,
        outputs,
        output_records: archive_output_records_for_outputs(archive, store_prefix, outputs)?,
        source_records: sources.records.iter().map(|record| (record.identity.clone(), record.clone())).collect(),
    })
}

struct ArchiveReceiptVerificationRequest<'a> {
    bundle: &'a ReceiptBundle,
    archive: &'a crunch_store::ArchiveListReport,
    state_dir: &'a Path,
    store_prefix: &'a str,
    context: &'a TrustVerificationContext,
    outputs: &'a [String],
}

fn verify_receipt_bundle_against_archive_report_with_source_state(
    request: &ArchiveReceiptVerificationRequest<'_>,
) -> Result<ReceiptVerifyReport, RunError> {
    verify_receipt_bundle_against_output_records(ReceiptVerificationRequest {
        bundle: request.bundle,
        store_prefix: request.store_prefix,
        context: request.context,
        outputs: request.outputs,
        output_records: archive_output_records_for_outputs(request.archive, request.store_prefix, request.outputs)?,
        source_records: read_source_records_by_identity(request.state_dir)?,
    })
}

struct ReceiptVerificationRequest<'a> {
    bundle: &'a ReceiptBundle,
    store_prefix: &'a str,
    context: &'a TrustVerificationContext,
    outputs: &'a [String],
    output_records: Vec<ReceiptRecord>,
    source_records: BTreeMap<String, crate::source_bundle::SourceRecord>,
}

fn verify_receipt_bundle_against_output_records(
    request: ReceiptVerificationRequest<'_>,
) -> Result<ReceiptVerifyReport, RunError> {
    let ReceiptVerificationRequest {
        bundle,
        store_prefix,
        context,
        outputs,
        output_records,
        source_records,
    } = request;
    let bundle_validation = validate_receipt_bundle(bundle)?;
    if outputs.is_empty() {
        return Err(RunError::Internal("receipt output verification requires at least one --output".to_string()));
    }
    let trust = validate_trust_snapshot(bundle, store_prefix, context)?;
    let (output_matches, signature_matches) =
        verify_output_records(bundle, &output_records, outputs, store_prefix, context)?;
    let source_matches = verify_source_records(bundle, &source_records)?;
    let verification = ReceiptVerifyReport {
        format: RECEIPT_BUNDLE_FORMAT,
        store_prefix: bundle.store_prefix.clone(),
        policy_hash: bundle.trust_snapshot.policy_hash.clone(),
        expected_policy_hash: context.expected_policy_hash.clone(),
        policy_hash_matched: true,
        valid_at_unix_s: context.valid_at_unix_s,
        trust_window_valid: true,
        public_key_digests: trust.public_key_digests,
        revocation_ref: trust.revocation_ref,
        bundle_blake3: bundle.bundle_blake3.clone(),
        evidence_complete: bundle_validation.evidence_complete,
        missing_evidence: bundle_validation.missing_evidence,
        output_matches,
        source_matches,
        signature_matches,
        non_claim: RECEIPT_BUNDLE_NON_CLAIM,
    };
    debug_assert!(verification.policy_hash_matched);
    debug_assert!(verification.trust_window_valid);
    Ok(verification)
}

pub fn import_verified_receipt_bundle(
    bundle: &ReceiptBundle,
    state_dir: &Path,
    store_prefix: &str,
    context: &TrustVerificationContext,
    outputs: &[String],
) -> Result<ReceiptImportReport, RunError> {
    verify_receipt_bundle_against_state_with_context(bundle, state_dir, store_prefix, context, outputs)?;
    import_receipt_bundle(bundle, state_dir)
}

fn import_verified_receipt_bundle_from_archive_report(
    request: ArchiveReceiptVerificationRequest<'_>,
) -> Result<ReceiptImportReport, RunError> {
    verify_receipt_bundle_against_archive_report_with_source_state(&request)?;
    import_receipt_bundle(request.bundle, request.state_dir)
}

pub fn import_receipt_bundle(bundle: &ReceiptBundle, state_dir: &Path) -> Result<ReceiptImportReport, RunError> {
    validate_receipt_bundle(bundle)?;
    let records_dir = state_dir.join(RECEIPT_STATE_DIR).join(RECEIPT_RECORDS_DIR);
    fs::create_dir_all(&records_dir)
        .map_err(|err| RunError::Internal(format!("creating receipt records dir {}: {err}", records_dir.display())))?;
    let target = records_dir.join(format!("{}.json", bundle.bundle_blake3));
    let should_write_bundle = plan_receipt_bundle_import(bundle, &target)?;
    let graph_plan = plan_semantic_graph_import(bundle, state_dir)?;
    let sidecar_plan = plan_attestation_sidecar_imports(bundle, state_dir, &bundle.store_prefix)?;
    if sidecar_plan.changed {
        write_attestation_sidecars(&sidecar_plan)?;
    }
    if graph_plan.changed {
        graph_plan
            .merged
            .save(&state_dir.join(SEMANTIC_GRAPH_FILE))
            .map_err(|err| RunError::Internal(err.to_string()))?;
    }
    if should_write_bundle {
        let tmp = target.with_extension(TEMP_FILE_EXTENSION);
        write_receipt_bundle(&tmp, bundle)?;
        fs::rename(&tmp, &target)
            .map_err(|err| RunError::Internal(format!("committing receipt bundle {}: {err}", target.display())))?;
    }
    let has_any_change = should_write_bundle || graph_plan.changed || sidecar_plan.changed;
    let outcome = ReceiptImportReport {
        imported: has_any_change,
        idempotent: !has_any_change,
        bundle_imported: should_write_bundle,
        graph_imported: graph_plan.changed,
        graph_nodes_imported: checked_u32(graph_plan.nodes_imported, "imported semantic graph node count")?,
        graph_edges_imported: checked_u32(graph_plan.edges_imported, "imported semantic graph edge count")?,
        attestation_sidecars_imported: checked_u32(sidecar_plan.writes.len(), "imported attestation sidecar count")?,
        bundle_blake3: bundle.bundle_blake3.clone(),
        non_claim: RECEIPT_BUNDLE_NON_CLAIM,
    };
    debug_assert_eq!(outcome.imported, !outcome.idempotent);
    debug_assert_eq!(outcome.bundle_blake3, bundle.bundle_blake3);
    Ok(outcome)
}

impl TrustVerificationContext {
    pub fn new(
        expected_policy_hash: String,
        valid_at_unix_s: u64,
        expected_revocation_ref: Option<String>,
        revoked_public_key_digests: Vec<String>,
    ) -> Self {
        Self {
            expected_policy_hash,
            valid_at_unix_s,
            expected_revocation_ref,
            revoked_public_key_digests: revoked_public_key_digests.into_iter().collect(),
            trusted_public_keys: Vec::new(),
        }
    }

    pub fn with_trusted_public_keys(mut self, trusted_public_keys: Vec<nix_compat::narinfo::VerifyingKey>) -> Self {
        self.trusted_public_keys = trusted_public_keys;
        self
    }
}

// r[impl mantle.artifact_auth_operational_receipt.trust]
#[cfg(test)]
pub fn artifact_auth_trust_snapshot<'a>(
    bundle: &'a ReceiptBundle,
    context: &'a TrustVerificationContext,
) -> crunch_build::artifact_auth::MantleArtifactAuthTrustSnapshot<'a> {
    crunch_build::artifact_auth::MantleArtifactAuthTrustSnapshot {
        policy_hash: &bundle.trust_snapshot.policy_hash,
        expected_policy_hash: &context.expected_policy_hash,
        valid_after_unix_s: bundle.trust_snapshot.valid_after_unix_s,
        valid_before_unix_s: bundle.trust_snapshot.valid_before_unix_s,
        valid_at_unix_s: context.valid_at_unix_s,
        revocation_ref: bundle.trust_snapshot.revocation_ref.as_deref(),
        expected_revocation_ref: context.expected_revocation_ref.as_deref(),
        trusted_public_keys: &context.trusted_public_keys,
        revoked_public_key_digests: &context.revoked_public_key_digests,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrustSnapshotValidation {
    public_key_digests: Vec<String>,
    revocation_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemanticGraphImportPlan {
    merged: crate::semantic_graph::SemanticGraph,
    changed: bool,
    nodes_imported: usize,
    edges_imported: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttestationSidecarImportPlan {
    writes: Vec<AttestationSidecarWrite>,
    changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttestationSidecarWrite {
    path: PathBuf,
    bytes: Vec<u8>,
}

fn plan_receipt_bundle_import(bundle: &ReceiptBundle, target: &Path) -> Result<bool, RunError> {
    if !target.exists() {
        return Ok(true);
    }
    let existing = read_receipt_bundle(target)?;
    if &existing != bundle {
        return Err(RunError::Internal(format!(
            "conflicting receipt bundle already exists for {}",
            bundle.bundle_blake3
        )));
    }
    Ok(false)
}

fn validate_trust_snapshot(
    bundle: &ReceiptBundle,
    store_prefix: &str,
    context: &TrustVerificationContext,
) -> Result<TrustSnapshotValidation, RunError> {
    validate_expected_policy_and_prefix(bundle, store_prefix, &context.expected_policy_hash)?;
    validate_trust_snapshot_shape(&bundle.trust_snapshot)?;
    validate_trust_window(bundle, context.valid_at_unix_s)?;
    let public_key_digests = validate_public_key_digests(&bundle.trust_snapshot.public_key_digests)?;
    validate_revocation_ref(
        bundle.trust_snapshot.revocation_ref.as_deref(),
        context.expected_revocation_ref.as_deref(),
    )?;
    reject_revoked_public_keys(&public_key_digests, &context.revoked_public_key_digests)?;
    validate_trusted_public_key_snapshot(&public_key_digests, &context.trusted_public_keys)?;
    Ok(TrustSnapshotValidation {
        public_key_digests,
        revocation_ref: bundle.trust_snapshot.revocation_ref.clone(),
    })
}

fn validate_trust_snapshot_shape(snapshot: &TrustSnapshot) -> Result<(), RunError> {
    validate_field("policy_hash", &snapshot.policy_hash)?;
    validate_public_key_digests(&snapshot.public_key_digests)?;
    if let Some(value) = &snapshot.revocation_ref {
        validate_field("revocation_ref", value)?;
    }
    if snapshot.valid_after_unix_s >= snapshot.valid_before_unix_s {
        return Err(RunError::Internal("receipt bundle trust window is empty".to_string()));
    }
    Ok(())
}

fn validate_trust_window(bundle: &ReceiptBundle, valid_at_unix_s: u64) -> Result<(), RunError> {
    if bundle.trust_snapshot.valid_after_unix_s >= bundle.trust_snapshot.valid_before_unix_s {
        return Err(RunError::Internal("receipt bundle trust window is empty".to_string()));
    }
    if valid_at_unix_s < bundle.trust_snapshot.valid_after_unix_s {
        return Err(RunError::Internal(format!(
            "receipt bundle trust snapshot is not valid until {}",
            bundle.trust_snapshot.valid_after_unix_s
        )));
    }
    if valid_at_unix_s >= bundle.trust_snapshot.valid_before_unix_s {
        return Err(RunError::Internal(format!(
            "receipt bundle trust snapshot expired at {}",
            bundle.trust_snapshot.valid_before_unix_s
        )));
    }
    Ok(())
}

fn validate_public_key_digests(digests: &[String]) -> Result<Vec<String>, RunError> {
    let mut sorted = BTreeSet::new();
    for digest in digests {
        validate_digest(digest)?;
        sorted.insert(digest.clone());
    }
    Ok(sorted.into_iter().collect())
}

fn validate_revocation_ref(bundle_ref: Option<&str>, expected_ref: Option<&str>) -> Result<(), RunError> {
    if let Some(value) = bundle_ref {
        validate_field("revocation_ref", value)?;
    }
    let Some(expected) = expected_ref else {
        return Ok(());
    };
    validate_field("expected_revocation_ref", expected)?;
    if bundle_ref != Some(expected) {
        return Err(RunError::Internal(format!(
            "receipt bundle revocation ref mismatch: bundle={} expected={}",
            bundle_ref.unwrap_or("<none>"),
            expected
        )));
    }
    Ok(())
}

fn reject_revoked_public_keys(
    public_key_digests: &[String],
    revoked_public_key_digests: &BTreeSet<String>,
) -> Result<(), RunError> {
    for digest in revoked_public_key_digests {
        validate_digest(digest)?;
        if public_key_digests.binary_search(digest).is_ok() {
            return Err(RunError::Internal(format!("receipt bundle signer key is revoked: {digest}")));
        }
    }
    Ok(())
}

fn validate_trusted_public_key_snapshot(
    public_key_digests: &[String],
    trusted_public_keys: &[nix_compat::narinfo::VerifyingKey],
) -> Result<(), RunError> {
    if trusted_public_keys.is_empty() {
        return Ok(());
    }
    if public_key_digests.is_empty() {
        return Err(RunError::Internal(
            "receipt bundle trust snapshot missing public key digest for trusted verification".to_string(),
        ));
    }
    let trusted_digests = trusted_public_keys.iter().map(public_key_digest).collect::<BTreeSet<_>>();
    if public_key_digests.iter().any(|digest| trusted_digests.contains(digest)) {
        return Ok(());
    }
    Err(RunError::Internal(
        "receipt bundle public key digests did not match configured trusted public keys".to_string(),
    ))
}

fn public_key_digest(key: &nix_compat::narinfo::VerifyingKey) -> String {
    blake3_digest_for_bytes(key.to_string().as_bytes())
}

fn plan_semantic_graph_import(bundle: &ReceiptBundle, state_dir: &Path) -> Result<SemanticGraphImportPlan, RunError> {
    let incoming_graph = semantic_graph_from_receipt_bundle(bundle)?;
    let path = state_dir.join(SEMANTIC_GRAPH_FILE);
    let existing = if path.is_file() {
        crate::semantic_graph::SemanticGraph::load(&path).map_err(|err| RunError::Internal(err.to_string()))?
    } else {
        crate::semantic_graph::SemanticGraph::empty()
    };
    merge_semantic_graph_import(existing, incoming_graph)
}

fn plan_attestation_sidecar_imports(
    bundle: &ReceiptBundle,
    state_dir: &Path,
    store_prefix: &str,
) -> Result<AttestationSidecarImportPlan, RunError> {
    assert!(store_prefix.starts_with('/'), "store prefix must be absolute");
    assert!(!store_prefix.contains(".."), "store prefix must stay normalized");
    let mut writes = Vec::with_capacity(bundle.records.len());
    for record in &bundle.records {
        if record.kind != ReceiptRecordKind::ArtifactAttestation && record.kind != ReceiptRecordKind::ClosureAttestation
        {
            continue;
        }
        let Some(encoded) = record.metadata.get("sidecar_payload_base64") else {
            continue;
        };
        let bytes = decode_sidecar_payload(record, encoded)?;
        let path = sidecar_import_path(record, state_dir, store_prefix)?;
        if path.is_file() {
            let existing = fs::read(&path)
                .map_err(|err| RunError::Internal(format!("reading imported sidecar {}: {err}", path.display())))?;
            if existing != bytes {
                return Err(RunError::Internal(format!(
                    "receipt attestation sidecar conflict for {} at {}",
                    record.identity,
                    path.display()
                )));
            }
            continue;
        }
        writes.push(AttestationSidecarWrite { path, bytes });
    }
    Ok(AttestationSidecarImportPlan {
        changed: !writes.is_empty(),
        writes,
    })
}

fn decode_sidecar_payload(record: &ReceiptRecord, encoded: &str) -> Result<Vec<u8>, RunError> {
    let bytes = data_encoding::BASE64
        .decode(encoded.as_bytes())
        .map_err(|err| RunError::Internal(format!("decoding embedded sidecar for {}: {err}", record.identity)))?;
    if bytes.len() > MAX_RECEIPT_EMBEDDED_SIDECAR_BYTES {
        return Err(RunError::Internal(format!(
            "embedded receipt sidecar exceeds {MAX_RECEIPT_EMBEDDED_SIDECAR_BYTES} bytes"
        )));
    }
    let digest = blake3_digest_for_bytes(&bytes);
    if digest != record.digest {
        return Err(RunError::Internal(format!("embedded sidecar digest mismatch for {}", record.identity)));
    }
    Ok(bytes)
}

fn sidecar_import_path(record: &ReceiptRecord, state_dir: &Path, store_prefix: &str) -> Result<PathBuf, RunError> {
    let store_path: nix_compat::store_path::StorePath<String> =
        nix_compat::store_path::StorePath::from_absolute_path_with_prefix(record.identity.as_bytes(), store_prefix)
            .map_err(|_| {
                RunError::Internal(format!(
                    "receipt sidecar identity is not under configured store prefix {store_prefix}: {}",
                    record.identity
                ))
            })?;
    debug_assert!(record.identity.starts_with(store_prefix));
    debug_assert!(!store_path.to_string().is_empty());
    match record.kind {
        ReceiptRecordKind::ArtifactAttestation => {
            Ok(crunch_store::artifact_attestation_file_path(state_dir, store_prefix, &store_path))
        }
        ReceiptRecordKind::ClosureAttestation => Ok(crunch_store::closure_attestation_file_path(
            state_dir,
            store_prefix,
            std::slice::from_ref(&store_path),
            crunch_attestation::ClosureSemantics::Runtime,
        )),
        ReceiptRecordKind::SourceRef
        | ReceiptRecordKind::ActionRef
        | ReceiptRecordKind::SandboxReport
        | ReceiptRecordKind::NetworkPolicy
        | ReceiptRecordKind::ReferenceScan
        | ReceiptRecordKind::OutputRef
        | ReceiptRecordKind::SemanticGraphEdge
        | ReceiptRecordKind::TrustBasis
        | ReceiptRecordKind::Signature => {
            Err(RunError::Internal(format!("receipt record kind {:?} has no attestation sidecar path", record.kind)))
        }
    }
}

fn write_attestation_sidecars(plan: &AttestationSidecarImportPlan) -> Result<(), RunError> {
    for write in &plan.writes {
        if let Some(parent) = write.path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| RunError::Internal(format!("creating sidecar dir {}: {err}", parent.display())))?;
        }
        let tmp = write.path.with_extension(TEMP_FILE_EXTENSION);
        fs::write(&tmp, &write.bytes)
            .map_err(|err| RunError::Internal(format!("writing sidecar temp {}: {err}", tmp.display())))?;
        fs::rename(&tmp, &write.path)
            .map_err(|err| RunError::Internal(format!("committing sidecar {}: {err}", write.path.display())))?;
    }
    Ok(())
}

fn semantic_graph_from_receipt_bundle(
    bundle: &ReceiptBundle,
) -> Result<crate::semantic_graph::SemanticGraph, RunError> {
    let mut nodes = BTreeMap::<String, crate::semantic_graph::SemanticNode>::new();
    let mut edges = Vec::with_capacity(bundle.records.len());
    for record in &bundle.records {
        if record.kind == ReceiptRecordKind::SemanticGraphEdge {
            edges.push(semantic_edge_from_receipt_record(record)?);
            continue;
        }
        if let Some(kind) = semantic_node_kind_for_receipt_record(&record.kind) {
            insert_receipt_graph_node(&mut nodes, record, kind)?;
        }
    }
    Ok(crate::semantic_graph::SemanticGraph {
        schema: crate::semantic_graph::SEMANTIC_GRAPH_SCHEMA.to_string(),
        inspection: crate::semantic_graph::empty_inspection_facts(),
        nodes: nodes.into_values().collect(),
        edges,
        aliases: Vec::new(),
    })
}

fn insert_receipt_graph_node(
    nodes: &mut BTreeMap<String, crate::semantic_graph::SemanticNode>,
    record: &ReceiptRecord,
    kind: crate::semantic_graph::SemanticNodeKind,
) -> Result<(), RunError> {
    let node = crate::semantic_graph::SemanticNode {
        id: record.identity.clone(),
        kind,
        digest: Some(record.digest.clone()),
        metadata: graph_node_metadata(record),
    };
    if let Some(existing) = nodes.get(&node.id) {
        if existing.kind != node.kind || existing.digest != node.digest || existing.metadata != node.metadata {
            return Err(RunError::Internal(format!("conflicting receipt graph node {}", node.id)));
        }
        return Ok(());
    }
    nodes.insert(node.id.clone(), node);
    Ok(())
}

fn graph_node_metadata(record: &ReceiptRecord) -> BTreeMap<String, String> {
    record
        .metadata
        .iter()
        .filter(|(key, _)| key.as_str() != "semantic_node_kind")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn semantic_node_kind_for_receipt_record(kind: &ReceiptRecordKind) -> Option<crate::semantic_graph::SemanticNodeKind> {
    match kind {
        ReceiptRecordKind::SourceRef => Some(crate::semantic_graph::SemanticNodeKind::SourceTree),
        ReceiptRecordKind::ActionRef => Some(crate::semantic_graph::SemanticNodeKind::Recipe),
        ReceiptRecordKind::SandboxReport => Some(crate::semantic_graph::SemanticNodeKind::SandboxProfile),
        ReceiptRecordKind::OutputRef => Some(crate::semantic_graph::SemanticNodeKind::StoreOutput),
        ReceiptRecordKind::TrustBasis => Some(crate::semantic_graph::SemanticNodeKind::Provider),
        _ => None,
    }
}

fn semantic_edge_from_receipt_record(record: &ReceiptRecord) -> Result<crate::semantic_graph::SemanticEdge, RunError> {
    let (kind, from, to) = parse_semantic_edge_identity(&record.identity)?;
    let edge = crate::semantic_graph::SemanticEdge {
        from,
        to,
        kind,
        metadata: record.metadata.clone(),
    };
    let digest = blake3_digest_for_json(&edge)?;
    if digest != record.digest {
        return Err(RunError::Internal(format!("semantic graph edge digest mismatch for {}", record.identity)));
    }
    Ok(edge)
}

fn parse_semantic_edge_identity(
    identity: &str,
) -> Result<(crate::semantic_graph::SemanticEdgeKind, String, String), RunError> {
    let Some((kind_raw, endpoints)) = identity.split_once(RECORD_SPEC_SEPARATOR) else {
        return Err(RunError::Internal(format!("invalid semantic graph edge identity {identity}")));
    };
    let Some((from, to)) = endpoints.split_once(SEMANTIC_EDGE_SEPARATOR) else {
        return Err(RunError::Internal(format!("invalid semantic graph edge identity {identity}")));
    };
    validate_field("semantic graph edge from", from)?;
    validate_field("semantic graph edge to", to)?;
    Ok((semantic_edge_kind_from_str(kind_raw)?, from.to_string(), to.to_string()))
}

fn semantic_edge_kind_from_str(raw: &str) -> Result<crate::semantic_graph::SemanticEdgeKind, RunError> {
    match raw {
        "depends-on" => Ok(crate::semantic_graph::SemanticEdgeKind::DependsOn),
        "produced-by" => Ok(crate::semantic_graph::SemanticEdgeKind::ProducedBy),
        "uses-source" => Ok(crate::semantic_graph::SemanticEdgeKind::UsesSource),
        "uses-sandbox" => Ok(crate::semantic_graph::SemanticEdgeKind::UsesSandbox),
        "uses-provider" => Ok(crate::semantic_graph::SemanticEdgeKind::UsesProvider),
        "supports-proof" => Ok(crate::semantic_graph::SemanticEdgeKind::SupportsProof),
        "requests-witness" => Ok(crate::semantic_graph::SemanticEdgeKind::RequestsWitness),
        "releases-as" => Ok(crate::semantic_graph::SemanticEdgeKind::ReleasesAs),
        "alias-of" => Ok(crate::semantic_graph::SemanticEdgeKind::AliasOf),
        other => Err(RunError::Internal(format!("unsupported semantic graph edge kind {other}"))),
    }
}

fn merge_semantic_graph_import(
    mut existing: crate::semantic_graph::SemanticGraph,
    incoming: crate::semantic_graph::SemanticGraph,
) -> Result<SemanticGraphImportPlan, RunError> {
    let incoming_node_count = incoming.nodes.len();
    let incoming_edge_count = incoming.edges.len();
    let mut node_addition_count = 0usize;
    let mut edge_addition_count = 0usize;
    for node in incoming.nodes {
        if merge_semantic_node(&mut existing, node)? {
            node_addition_count = node_addition_count.saturating_add(1);
        }
    }
    for edge in incoming.edges {
        if merge_semantic_edge(&mut existing, edge)? {
            edge_addition_count = edge_addition_count.saturating_add(1);
        }
    }
    if node_addition_count > 0 || edge_addition_count > 0 {
        // A v1 receipt imports a provenance projection, not evidence of a
        // complete configured/action evaluation of the merged graph.
        existing.inspection.state = crate::semantic_graph::EvaluationState::Partial;
    }
    sort_semantic_graph(&mut existing);
    existing.validate().map_err(|err| RunError::Internal(err.to_string()))?;
    let is_changed = node_addition_count > 0 || edge_addition_count > 0;
    debug_assert!(node_addition_count <= incoming_node_count);
    debug_assert!(edge_addition_count <= incoming_edge_count);
    Ok(SemanticGraphImportPlan {
        merged: existing,
        changed: is_changed,
        nodes_imported: node_addition_count,
        edges_imported: edge_addition_count,
    })
}

fn merge_semantic_node(
    graph: &mut crate::semantic_graph::SemanticGraph,
    imported: crate::semantic_graph::SemanticNode,
) -> Result<bool, RunError> {
    let Some(existing) = graph.nodes.iter_mut().find(|node| node.id == imported.id) else {
        graph.nodes.push(imported);
        return Ok(true);
    };
    if existing.kind != imported.kind {
        return Err(RunError::Internal(format!("semantic graph node conflict for {}", imported.id)));
    }
    if let (Some(current), Some(incoming)) = (&existing.digest, &imported.digest)
        && current != incoming
    {
        return Err(RunError::Internal(format!("semantic graph node digest conflict for {}", imported.id)));
    }
    let mut is_changed = false;
    if existing.digest.is_none() && imported.digest.is_some() {
        existing.digest = imported.digest;
        is_changed = true;
    }
    for (key, value) in imported.metadata {
        if let Some(current) = existing.metadata.get(&key) {
            if current != &value {
                return Err(RunError::Internal(format!(
                    "semantic graph node metadata conflict for {} key {}",
                    imported.id, key
                )));
            }
            continue;
        }
        existing.metadata.insert(key, value);
        is_changed = true;
    }
    debug_assert_eq!(existing.id, imported.id);
    debug_assert_eq!(existing.kind, imported.kind);
    Ok(is_changed)
}

fn merge_semantic_edge(
    graph: &mut crate::semantic_graph::SemanticGraph,
    imported: crate::semantic_graph::SemanticEdge,
) -> Result<bool, RunError> {
    let key_matches = |edge: &crate::semantic_graph::SemanticEdge| {
        edge.from == imported.from && edge.to == imported.to && edge.kind == imported.kind
    };
    if let Some(existing) = graph.edges.iter().find(|edge| key_matches(edge)) {
        if existing.metadata != imported.metadata {
            return Err(RunError::Internal(format!(
                "semantic graph edge metadata conflict for {}:{}->{}",
                imported.kind, imported.from, imported.to
            )));
        }
        return Ok(false);
    }
    graph.edges.push(imported);
    Ok(true)
}

fn sort_semantic_graph(graph: &mut crate::semantic_graph::SemanticGraph) {
    graph.nodes.sort_by(|left, right| left.id.cmp(&right.id));
    graph.edges.sort_by(|left, right| {
        (left.kind.clone(), left.from.clone(), left.to.clone()).cmp(&(
            right.kind.clone(),
            right.from.clone(),
            right.to.clone(),
        ))
    });
    graph.aliases.sort_by(|left, right| {
        (left.alias.clone(), left.target.clone()).cmp(&(right.alias.clone(), right.target.clone()))
    });
}

fn record_from_spec(spec: &ReceiptRecordSpec) -> ReceiptRecord {
    ReceiptRecord {
        kind: spec.kind.clone(),
        identity: spec.identity.clone(),
        digest: spec.digest.clone(),
        metadata: BTreeMap::new(),
    }
}

fn normalize_receipt_records(mut records: Vec<ReceiptRecord>) -> Result<Vec<ReceiptRecord>, RunError> {
    records.sort_by_key(record_total_key);
    let mut normalized = Vec::with_capacity(records.len());
    let mut exact_seen = BTreeSet::new();
    for record in records {
        validate_record(&record)?;
        let total_key = record_total_key(&record);
        if exact_seen.insert(total_key) {
            normalized.push(record);
        }
    }
    reject_duplicate_records(&normalized)?;
    normalized.sort_by_key(record_key);
    Ok(normalized)
}

fn validate_record(record: &ReceiptRecord) -> Result<(), RunError> {
    validate_field("identity", &record.identity)?;
    validate_digest(&record.digest)?;
    validate_metadata(&record.metadata)?;
    validate_embedded_sidecar_digest(record)
}

fn validate_embedded_sidecar_digest(record: &ReceiptRecord) -> Result<(), RunError> {
    let Some(encoded) = record.metadata.get("sidecar_payload_base64") else {
        return Ok(());
    };
    decode_sidecar_payload(record, encoded)?;
    Ok(())
}

fn classify_missing_evidence(bundle: &ReceiptBundle) -> Vec<ReceiptRecordKind> {
    if bundle.claim_strength == ClaimStrengthRequest::Diagnostic {
        return Vec::new();
    }
    let present = bundle.records.iter().map(|record| record.kind.clone()).collect::<BTreeSet<_>>();
    let required = [
        ReceiptRecordKind::SourceRef,
        ReceiptRecordKind::ActionRef,
        ReceiptRecordKind::SandboxReport,
        ReceiptRecordKind::NetworkPolicy,
        ReceiptRecordKind::ReferenceScan,
        ReceiptRecordKind::OutputRef,
        ReceiptRecordKind::ArtifactAttestation,
        ReceiptRecordKind::TrustBasis,
        ReceiptRecordKind::Signature,
    ];
    required.iter().filter(|kind| !present.contains(*kind)).cloned().collect::<Vec<_>>()
}

fn reject_duplicate_records(records: &[ReceiptRecord]) -> Result<(), RunError> {
    let mut seen = BTreeMap::<String, String>::new();
    for record in records {
        validate_record(record)?;
        let key = record_key(record);
        let value = record_value_key(record);
        if let Some(existing) = seen.insert(key.clone(), value.clone())
            && existing != value
        {
            return Err(RunError::Internal(format!("duplicate receipt record {key}")));
        }
    }
    Ok(())
}

fn record_key(record: &ReceiptRecord) -> String {
    format!("{:?}:{}", record.kind, record.identity)
}

fn record_total_key(record: &ReceiptRecord) -> String {
    format!("{}:{}", record_key(record), record_value_key(record))
}

fn record_value_key(record: &ReceiptRecord) -> String {
    format!("{}:{:?}", record.digest, record.metadata)
}

fn digest_bundle_without_digest(bundle: &ReceiptBundle) -> Result<String, RunError> {
    let mut clone = bundle.clone();
    clone.bundle_blake3.clear();
    let encoded = serde_json::to_vec(&clone)
        .map_err(|err| RunError::Internal(format!("serializing receipt bundle for digest: {err}")))?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

fn validate_field(label: impl AsRef<str>, value: &str) -> Result<(), RunError> {
    let label = label.as_ref();
    if value.is_empty() {
        return Err(RunError::Internal(format!("invalid receipt {label}: '{value}'")));
    }
    if value.len() > MAX_RECEIPT_FIELD_BYTES {
        return Err(RunError::Internal(format!("invalid receipt {label}: '{value}'")));
    }
    if value.contains('\0') {
        return Err(RunError::Internal(format!("invalid receipt {label}: '{value}'")));
    }
    if value.contains("..") {
        return Err(RunError::Internal(format!("invalid receipt {label}: '{value}'")));
    }
    Ok(())
}

fn validate_metadata(metadata: &BTreeMap<String, String>) -> Result<(), RunError> {
    if metadata.len() > MAX_RECEIPT_METADATA_ENTRIES {
        return Err(RunError::Internal(format!("receipt metadata entry count exceeds {MAX_RECEIPT_METADATA_ENTRIES}")));
    }
    let mut total_bytes = 0usize;
    for (key, value) in metadata {
        validate_field("metadata key", key)?;
        if key == "sidecar_payload_base64" {
            validate_sidecar_payload_field(value)?;
        } else {
            validate_field("metadata value", value)?;
        }
        total_bytes = total_bytes.saturating_add(key.len()).saturating_add(value.len());
    }
    if total_bytes > MAX_RECEIPT_METADATA_BYTES {
        return Err(RunError::Internal(format!("receipt metadata exceeds {MAX_RECEIPT_METADATA_BYTES} bytes")));
    }
    Ok(())
}

fn validate_sidecar_payload_field(value: &str) -> Result<(), RunError> {
    if value.is_empty() || value.contains('\0') || value.len() > MAX_RECEIPT_METADATA_BYTES {
        return Err(RunError::Internal("invalid receipt embedded sidecar payload".to_string()));
    }
    Ok(())
}

fn validate_digest(value: &str) -> Result<(), RunError> {
    validate_field("digest", value)?;
    let is_digest_like = value.starts_with(BLAKE3_DIGEST_PREFIX)
        || value.starts_with(SHA256_DIGEST_PREFIX)
        || value.len() == DIGEST_HEX_CHARS;
    if !is_digest_like {
        return Err(RunError::Internal(format!("receipt digest must be blake3:/sha256:/hex, got '{value}'")));
    }
    Ok(())
}

fn blake3_digest_for_bytes(bytes: &[u8]) -> String {
    format!("{BLAKE3_DIGEST_PREFIX}{}", blake3::hash(bytes).to_hex())
}

fn blake3_digest_for_json(value: &impl Serialize) -> Result<String, RunError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|err| RunError::Internal(format!("serializing receipt evidence for digest: {err}")))?;
    Ok(blake3_digest_for_bytes(&bytes))
}

fn record_summary(record: &ReceiptRecord) -> ReceiptRecordSummary {
    ReceiptRecordSummary {
        kind: record.kind.clone(),
        identity: record.identity.clone(),
        digest: record.digest.clone(),
    }
}

fn output_identities(bundle: &ReceiptBundle) -> Vec<String> {
    bundle
        .records
        .iter()
        .filter(|record| record.kind == ReceiptRecordKind::OutputRef)
        .map(|record| record.identity.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn checked_u32(count: usize, label: &str) -> Result<u32, RunError> {
    u32::try_from(count).map_err(|_| RunError::Internal(format!("{label} does not fit in u32: {count}")))
}

fn validate_expected_policy_and_prefix(
    bundle: &ReceiptBundle,
    store_prefix: &str,
    expected_policy_hash: impl AsRef<str>,
) -> Result<(), RunError> {
    let expected_policy_hash = expected_policy_hash.as_ref();
    validate_field("expected_policy_hash", expected_policy_hash)?;
    if bundle.store_prefix != store_prefix {
        return Err(RunError::Internal(format!(
            "receipt bundle store prefix mismatch: bundle={} local={}",
            bundle.store_prefix, store_prefix
        )));
    }
    if bundle.trust_snapshot.policy_hash != expected_policy_hash {
        return Err(RunError::Internal(format!(
            "receipt bundle policy hash mismatch: bundle={} expected={}",
            bundle.trust_snapshot.policy_hash, expected_policy_hash
        )));
    }
    Ok(())
}

fn verify_output_records(
    bundle: &ReceiptBundle,
    local_records: &[ReceiptRecord],
    outputs: &[String],
    store_prefix: &str,
    context: &TrustVerificationContext,
) -> Result<(Vec<ReceiptOutputMatch>, Vec<ReceiptSignatureMatch>), RunError> {
    if local_records.is_empty() {
        return Err(RunError::Internal("missing output facts for receipt outputs".to_string()));
    }
    let bundle_outputs = bundle_output_records(bundle);
    if bundle_outputs.is_empty() {
        return Err(RunError::Internal("receipt bundle is missing output-ref evidence".to_string()));
    }
    let mut matches = Vec::with_capacity(local_records.len());
    let mut signature_matches = Vec::with_capacity(local_records.len());
    for local in local_records {
        if !selector_matches_record(outputs, &local.identity, local.metadata.get("pathinfo_store_path")) {
            continue;
        }
        let Some(bundle_record) = bundle_outputs.get(&local.identity) else {
            return Err(RunError::Internal(format!("receipt bundle is missing output-ref for {}", local.identity)));
        };
        if bundle_record.digest != local.digest {
            return Err(RunError::Internal(format!("receipt output-ref digest mismatch for {}", local.identity)));
        }
        if let Some(signature_match) = verify_output_signature_trust(local, store_prefix, context)? {
            signature_matches.push(signature_match);
        }
        matches.push(output_match_from_record(bundle_record, local)?);
    }
    if matches.is_empty() {
        return Err(RunError::Internal("missing output facts for receipt outputs".to_string()));
    }
    debug_assert!(matches.len() <= local_records.len());
    debug_assert!(signature_matches.len() <= matches.len());
    Ok((matches, signature_matches))
}

fn bundle_output_records(bundle: &ReceiptBundle) -> BTreeMap<String, &ReceiptRecord> {
    bundle
        .records
        .iter()
        .filter(|record| record.kind == ReceiptRecordKind::OutputRef)
        .map(|record| (record.identity.clone(), record))
        .collect()
}

fn verify_source_records(
    bundle: &ReceiptBundle,
    source_records: &BTreeMap<String, crate::source_bundle::SourceRecord>,
) -> Result<Vec<ReceiptSourceMatch>, RunError> {
    let source_refs = bundle
        .records
        .iter()
        .filter(|record| record.kind == ReceiptRecordKind::SourceRef)
        .collect::<Vec<_>>();
    let mut matches = Vec::with_capacity(source_refs.len());
    for source_ref in source_refs {
        let Some(source) = source_records.get(&source_ref.identity) else {
            return Err(RunError::Internal(format!(
                "missing source record for receipt source-ref {}",
                source_ref.identity
            )));
        };
        let expected_digest = format!("{BLAKE3_DIGEST_PREFIX}{}", source.content_blake3);
        if source_ref.digest != expected_digest {
            return Err(RunError::Internal(format!("source-ref digest mismatch for {}", source_ref.identity)));
        }
        matches.push(ReceiptSourceMatch {
            identity: source_ref.identity.clone(),
            record_digest: source_ref.digest.clone(),
            source_blake3: source.content_blake3.clone(),
            payload_bytes: source.payload_bytes,
            file_count: checked_u32(source.files.len(), "source record file count")?,
        });
    }
    debug_assert!(matches.len() <= bundle.records.len());
    debug_assert!(matches.iter().all(|matched| source_records.contains_key(&matched.identity)));
    Ok(matches)
}

fn selector_matches_record(outputs: &[String], logical_path: &str, store_path: Option<&String>) -> bool {
    outputs.iter().any(|output| output == logical_path || store_path.is_some_and(|path| output == path))
}

fn output_match_from_record(
    bundle_record: &ReceiptRecord,
    local_record: &ReceiptRecord,
) -> Result<ReceiptOutputMatch, RunError> {
    let nar_sha256 = required_metadata(local_record, "nar_sha256")?;
    let nar_size_bytes = parse_u64_metadata(local_record, "nar_size_bytes")?;
    Ok(ReceiptOutputMatch {
        identity: local_record.identity.clone(),
        record_digest: bundle_record.digest.clone(),
        local_digest: local_record.digest.clone(),
        nar_sha256,
        nar_size_bytes,
    })
}

fn verify_output_signature_trust(
    record: &ReceiptRecord,
    store_prefix: &str,
    context: &TrustVerificationContext,
) -> Result<Option<ReceiptSignatureMatch>, RunError> {
    if context.trusted_public_keys.is_empty() {
        return Ok(None);
    }
    let signatures = metadata_list(record, "signatures")?;
    if signatures.is_empty() {
        return Err(RunError::Internal(format!(
            "receipt output {} has no signatures for trusted verification",
            record.identity
        )));
    }
    let fingerprint = output_record_fingerprint(record, store_prefix)?;
    let mut trusted_count = 0usize;
    let mut trusted_public_key_digests = BTreeSet::new();
    for signature in &signatures {
        let parsed = nix_compat::narinfo::SignatureRef::parse(signature).map_err(|err| {
            RunError::Internal(format!("invalid receipt output signature for {}: {err}", record.identity))
        })?;
        for key in &context.trusted_public_keys {
            if key.verify(&fingerprint, &parsed) {
                trusted_count = trusted_count.saturating_add(1);
                trusted_public_key_digests.insert(public_key_digest(key));
            }
        }
    }
    if trusted_count == 0 {
        return Err(RunError::Internal(format!(
            "receipt output signatures for {} did not match configured trusted public keys",
            record.identity
        )));
    }
    debug_assert!(trusted_count <= signatures.len().saturating_mul(context.trusted_public_keys.len()));
    debug_assert!(!trusted_public_key_digests.is_empty());
    Ok(Some(ReceiptSignatureMatch {
        identity: record.identity.clone(),
        trusted_signature_count: checked_u32(trusted_count, "trusted signature count")?,
        total_signature_count: checked_u32(signatures.len(), "total signature count")?,
        trusted_public_key_digests: trusted_public_key_digests.into_iter().collect(),
    }))
}

fn output_record_fingerprint(record: &ReceiptRecord, store_prefix: &str) -> Result<String, RunError> {
    let store_path: nix_compat::store_path::StorePath<String> =
        nix_compat::store_path::StorePath::from_absolute_path_with_prefix(record.identity.as_bytes(), store_prefix)
            .map_err(|_| {
                RunError::Internal(format!("receipt output identity is not under {store_prefix}: {}", record.identity))
            })?;
    let nar_sha256 = decode_nar_sha256(&required_metadata(record, "nar_sha256")?)?;
    let nar_size_bytes = parse_u64_metadata(record, "nar_size_bytes")?;
    let references: Vec<nix_compat::store_path::StorePath<String>> = metadata_list(record, "references")?
        .into_iter()
        .map(|reference| {
            nix_compat::store_path::StorePath::from_bytes(reference.as_bytes())
                .map_err(|_| RunError::Internal(format!("receipt output reference is not a store path: {reference}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let reference_refs = references.iter().map(|reference| reference.as_ref()).collect::<Vec<_>>();
    let fingerprint = nix_compat::narinfo::fingerprint_with_store_dir(
        &store_path.as_ref(),
        &nar_sha256,
        nar_size_bytes,
        reference_refs.iter(),
        store_prefix,
    );
    debug_assert!(!fingerprint.is_empty());
    debug_assert!(fingerprint.contains(&record.identity));
    Ok(fingerprint)
}

fn decode_nar_sha256(hex: &str) -> Result<[u8; 32], RunError> {
    let bytes = data_encoding::HEXLOWER
        .decode(hex.as_bytes())
        .map_err(|err| RunError::Internal(format!("receipt nar_sha256 is not hex: {err}")))?;
    bytes.try_into().map_err(|bytes: Vec<u8>| {
        RunError::Internal(format!("receipt nar_sha256 length is {}, expected 32", bytes.len()))
    })
}

fn metadata_list(record: &ReceiptRecord, key: &str) -> Result<Vec<String>, RunError> {
    let Some(raw) = record.metadata.get(key) else {
        return Ok(Vec::new());
    };
    validate_field(key, raw)?;
    Ok(raw.split(',').filter(|item| !item.is_empty()).map(ToString::to_string).collect())
}

fn required_metadata(record: &ReceiptRecord, key: &str) -> Result<String, RunError> {
    record
        .metadata
        .get(key)
        .cloned()
        .ok_or_else(|| RunError::Internal(format!("receipt local output metadata missing {key}")))
}

fn parse_u64_metadata(record: &ReceiptRecord, key: &str) -> Result<u64, RunError> {
    let value = required_metadata(record, key)?;
    value
        .parse::<u64>()
        .map_err(|err| RunError::Internal(format!("receipt local output metadata {key} is not u64: {err}")))
}

fn local_output_records_for_outputs(
    state_dir: &Path,
    store_prefix: &str,
    outputs: &[String],
) -> Result<Vec<ReceiptRecord>, RunError> {
    let records = collect_pathinfo_records_for_outputs(state_dir, store_prefix, outputs)?;
    Ok(records.into_iter().filter(|record| record.kind == ReceiptRecordKind::OutputRef).collect())
}

fn require_archive_store_prefix(archive: &crunch_store::ArchiveListReport, store_prefix: &str) -> Result<(), RunError> {
    if archive.store_prefix != store_prefix {
        return Err(RunError::Internal(format!(
            "receipt archive store prefix mismatch: archive={} expected={}",
            archive.store_prefix, store_prefix
        )));
    }
    Ok(())
}

fn archive_output_records_for_outputs(
    archive: &crunch_store::ArchiveListReport,
    store_prefix: &str,
    outputs: &[String],
) -> Result<Vec<ReceiptRecord>, RunError> {
    require_archive_store_prefix(archive, store_prefix)?;
    let mut records = Vec::with_capacity(archive.paths.len());
    for path in &archive.paths {
        if !archive_path_matches_outputs(path, store_prefix, outputs) {
            continue;
        }
        records.push(output_record_from_archive_path(path, store_prefix)?);
    }
    Ok(records)
}

fn archive_path_matches_outputs(
    path: &crunch_store::ArchiveListedPath,
    store_prefix: &str,
    outputs: &[String],
) -> bool {
    let logical_path = format!("{store_prefix}/{}", path.store_path);
    outputs.iter().any(|output| output == &path.store_path || output == &logical_path)
}

fn output_record_from_archive_path(
    path: &crunch_store::ArchiveListedPath,
    store_prefix: &str,
) -> Result<ReceiptRecord, RunError> {
    let logical_path = format!("{store_prefix}/{}", path.store_path);
    let mut metadata = BTreeMap::new();
    metadata.insert("evidence_source".to_string(), "store-archive".to_string());
    metadata.insert("pathinfo_store_path".to_string(), path.store_path.clone());
    metadata.insert("nar_sha256".to_string(), path.nar_sha256_hex.clone());
    metadata.insert("nar_size_bytes".to_string(), path.nar_size.to_string());
    metadata.insert("reference_count".to_string(), path.reference_count.to_string());
    metadata.insert("signature_count".to_string(), path.signature_count.to_string());
    insert_joined_metadata(&mut metadata, "references", path.references.iter().cloned());
    insert_joined_metadata(&mut metadata, "signatures", path.signatures.iter().cloned());
    if let Some(deriver) = &path.deriver {
        metadata.insert("deriver".to_string(), deriver.clone());
    }
    let record = ReceiptRecord {
        kind: ReceiptRecordKind::OutputRef,
        identity: logical_path,
        digest: blake3_digest_for_json(&archive_path_digest_payload(path, store_prefix))?,
        metadata,
    };
    debug_assert!(record.identity.starts_with(store_prefix));
    debug_assert_eq!(record.kind, ReceiptRecordKind::OutputRef);
    Ok(record)
}

fn archive_path_digest_payload(path: &crunch_store::ArchiveListedPath, store_prefix: &str) -> BTreeMap<String, String> {
    let mut payload = BTreeMap::new();
    payload.insert("logical_path".to_string(), format!("{store_prefix}/{}", path.store_path));
    payload.insert("store_path".to_string(), path.store_path.clone());
    payload.insert("nar_sha256".to_string(), path.nar_sha256_hex.clone());
    payload.insert("nar_size_bytes".to_string(), path.nar_size.to_string());
    payload.insert("references".to_string(), joined_sorted(path.references.iter().cloned()));
    payload.insert("signatures".to_string(), joined_sorted(path.signatures.iter().cloned()));
    if let Some(deriver) = &path.deriver {
        payload.insert("deriver".to_string(), deriver.clone());
    }
    if let Some(ca) = &path.ca {
        payload.insert("ca".to_string(), ca.clone());
    }
    payload
}

fn gather_receipt_records_from_state(
    state_dir: &Path,
    store_prefix: &str,
    outputs: &[String],
) -> Result<Vec<ReceiptRecord>, RunError> {
    if outputs.is_empty() {
        return Ok(Vec::new());
    }
    let mut records = collect_pathinfo_records_for_outputs(state_dir, store_prefix, outputs)?;
    records.extend(collect_semantic_graph_records_for_outputs(state_dir, store_prefix, outputs)?);
    normalize_receipt_records(records)
}

fn collect_pathinfo_records_for_outputs(
    state_dir: &Path,
    store_prefix: &str,
    outputs: &[String],
) -> Result<Vec<ReceiptRecord>, RunError> {
    let db_path = state_dir.join(PATHINFO_DB_FILE);
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("creating PathInfo reader runtime: {err}")))?;
    runtime.block_on(collect_pathinfo_records_for_outputs_async(
        db_path,
        state_dir.to_path_buf(),
        store_prefix.to_string(),
        outputs.to_vec(),
    ))
}

async fn collect_pathinfo_records_for_outputs_async(
    db_path: PathBuf,
    state_dir: PathBuf,
    store_prefix: String,
    outputs: Vec<String>,
) -> Result<Vec<ReceiptRecord>, RunError> {
    debug_assert!(store_prefix.starts_with('/'));
    debug_assert!(outputs.len() <= MAX_RECEIPT_RECORDS);
    let service = RedbPathInfoService::new("receipt-bundle-pathinfo".to_string(), RedbPathInfoServiceConfig {
        path: Some(db_path.clone()),
        cache_size: None,
        read_only: true,
    })
    .await
    .map_err(|err| RunError::Internal(format!("opening PathInfo database {}: {err}", db_path.display())))?;
    let mut records = Vec::with_capacity(outputs.len().min(MAX_RECEIPT_RECORDS));
    let mut stream = service.list();
    for _ in 0..MAX_RECEIPT_RECORDS {
        let Some(result) = stream.next().await else { break };
        let path_info = result.map_err(|err| RunError::Internal(format!("listing PathInfo database: {err}")))?;
        if !pathinfo_matches_outputs(&path_info, &store_prefix, &outputs) {
            continue;
        }
        records.push(output_record_from_pathinfo(&path_info, &store_prefix)?);
        records.extend(signature_records_for_pathinfo(&store_prefix, &path_info)?);
        records.extend(attestation_records_for_pathinfo(&state_dir, &store_prefix, &path_info)?);
    }
    Ok(records)
}

fn pathinfo_matches_outputs(path_info: &PathInfo, store_prefix: &str, outputs: &[String]) -> bool {
    let store_path = path_info.store_path.to_string();
    let logical_path = path_info.store_path.to_absolute_path_with_prefix(store_prefix);
    outputs.iter().any(|output| output == &store_path || output == &logical_path)
}

fn output_record_from_pathinfo(path_info: &PathInfo, store_prefix: &str) -> Result<ReceiptRecord, RunError> {
    let logical_path = path_info.store_path.to_absolute_path_with_prefix(store_prefix);
    let nar_sha256 = data_encoding::HEXLOWER.encode(&path_info.nar_sha256);
    let mut metadata = BTreeMap::new();
    metadata.insert("evidence_source".to_string(), PATHINFO_DB_FILE.to_string());
    metadata.insert("pathinfo_store_path".to_string(), path_info.store_path.to_string());
    metadata.insert("nar_sha256".to_string(), nar_sha256.clone());
    metadata.insert("nar_size_bytes".to_string(), path_info.nar_size.to_string());
    metadata.insert("reference_count".to_string(), path_info.references.len().to_string());
    metadata.insert("signature_count".to_string(), path_info.signatures.len().to_string());
    insert_joined_metadata(&mut metadata, "references", path_info.references.iter().map(ToString::to_string));
    insert_joined_metadata(&mut metadata, "signatures", path_info.signatures.iter().map(ToString::to_string));
    if let Some(deriver) = &path_info.deriver {
        metadata.insert("deriver".to_string(), deriver.to_string());
    }
    let digest = blake3_digest_for_json(&pathinfo_digest_payload(path_info, store_prefix))?;
    let record = ReceiptRecord {
        kind: ReceiptRecordKind::OutputRef,
        identity: logical_path,
        digest,
        metadata,
    };
    debug_assert!(record.identity.starts_with(store_prefix));
    debug_assert_eq!(record.kind, ReceiptRecordKind::OutputRef);
    Ok(record)
}

fn pathinfo_digest_payload(path_info: &PathInfo, store_prefix: &str) -> BTreeMap<String, String> {
    let mut payload = BTreeMap::new();
    payload.insert("logical_path".to_string(), path_info.store_path.to_absolute_path_with_prefix(store_prefix));
    payload.insert("store_path".to_string(), path_info.store_path.to_string());
    payload.insert("nar_sha256".to_string(), data_encoding::HEXLOWER.encode(&path_info.nar_sha256));
    payload.insert("nar_size_bytes".to_string(), path_info.nar_size.to_string());
    payload.insert("references".to_string(), joined_sorted(path_info.references.iter().map(ToString::to_string)));
    payload.insert("signatures".to_string(), joined_sorted(path_info.signatures.iter().map(ToString::to_string)));
    if let Some(deriver) = &path_info.deriver {
        payload.insert("deriver".to_string(), deriver.to_string());
    }
    if let Some(ca) = &path_info.ca {
        payload.insert("ca".to_string(), format!("{ca:?}"));
    }
    payload
}

fn signature_records_for_pathinfo(store_prefix: &str, path_info: &PathInfo) -> Result<Vec<ReceiptRecord>, RunError> {
    let logical_path = path_info.store_path.to_absolute_path_with_prefix(store_prefix);
    let mut records = Vec::with_capacity(path_info.signatures.len());
    for signature in &path_info.signatures {
        let signature_text = signature.to_string();
        let mut metadata = BTreeMap::new();
        metadata.insert("output".to_string(), logical_path.clone());
        metadata.insert("signer".to_string(), signature.name().to_string());
        metadata.insert("signature".to_string(), signature_text.clone());
        records.push(ReceiptRecord {
            kind: ReceiptRecordKind::Signature,
            identity: format!("{}#{}", logical_path, signature.name()),
            digest: blake3_digest_for_bytes(signature_text.as_bytes()),
            metadata,
        });
    }
    Ok(records)
}

fn attestation_records_for_pathinfo(
    state_dir: &Path,
    store_prefix: &str,
    path_info: &PathInfo,
) -> Result<Vec<ReceiptRecord>, RunError> {
    let logical_path = path_info.store_path.to_absolute_path_with_prefix(store_prefix);
    let artifact = crunch_store::artifact_attestation_file_path(state_dir, store_prefix, &path_info.store_path);
    let closure = crunch_store::closure_attestation_file_path(
        state_dir,
        store_prefix,
        std::slice::from_ref(&path_info.store_path),
        crunch_attestation::ClosureSemantics::Runtime,
    );
    let mut records = Vec::new();
    if artifact.is_file() {
        records.push(sidecar_record(ReceiptRecordKind::ArtifactAttestation, &logical_path, &artifact)?);
    }
    if closure.is_file() {
        records.push(sidecar_record(ReceiptRecordKind::ClosureAttestation, &logical_path, &closure)?);
    }
    Ok(records)
}

fn sidecar_record(kind: ReceiptRecordKind, identity: &str, path: &Path) -> Result<ReceiptRecord, RunError> {
    let bytes = fs::read(path)
        .map_err(|err| RunError::Internal(format!("reading evidence sidecar {}: {err}", path.display())))?;
    if bytes.len() > MAX_RECEIPT_EMBEDDED_SIDECAR_BYTES {
        return Err(RunError::Internal(format!(
            "receipt sidecar {} exceeds {MAX_RECEIPT_EMBEDDED_SIDECAR_BYTES} byte embedding limit",
            path.display()
        )));
    }
    let mut metadata = BTreeMap::new();
    if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
        metadata.insert("sidecar_file".to_string(), file_name.to_string());
    }
    metadata.insert("sidecar_bytes".to_string(), bytes.len().to_string());
    metadata.insert("sidecar_payload_base64".to_string(), data_encoding::BASE64.encode(&bytes));
    let record = ReceiptRecord {
        kind,
        identity: identity.to_string(),
        digest: blake3_digest_for_bytes(&bytes),
        metadata,
    };
    debug_assert!(!record.identity.is_empty());
    debug_assert!(record.metadata.contains_key("sidecar_payload_base64"));
    Ok(record)
}

fn collect_semantic_graph_records_for_outputs(
    state_dir: &Path,
    store_prefix: &str,
    outputs: &[String],
) -> Result<Vec<ReceiptRecord>, RunError> {
    let path = state_dir.join(SEMANTIC_GRAPH_FILE);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let graph = crate::semantic_graph::SemanticGraph::load(&path).map_err(|err| RunError::Internal(err.to_string()))?;
    let source_records = read_source_records_by_identity(state_dir)?;
    let mut records = Vec::with_capacity(MAX_RECEIPT_RECORDS);
    for query in graph_queries_for_outputs(store_prefix, outputs) {
        let result = match graph.graph_for_root(&query) {
            Ok(result) => result,
            Err(crate::semantic_graph::SemanticGraphError::Incomplete(_)) => continue,
            Err(error) => return Err(RunError::Internal(format!("querying receipt semantic provenance: {error}"))),
        };
        records.extend(records_from_graph_nodes(&result.nodes, &source_records)?);
        // Receipt v1 carries semantic provenance only. Typed configured/action
        // facts remain in the saved graph; do not export dangling references to
        // node kinds the receipt format cannot reconstruct.
        let typed: BTreeSet<_> = result
            .nodes
            .iter()
            .filter(|node| {
                matches!(
                    node.kind,
                    crate::semantic_graph::SemanticNodeKind::ConfiguredTarget
                        | crate::semantic_graph::SemanticNodeKind::Action
                )
            })
            .map(|node| node.id.as_str())
            .collect();
        let edges: Vec<_> = result
            .edges
            .iter()
            .copied()
            .filter(|edge| !typed.contains(edge.from.as_str()) && !typed.contains(edge.to.as_str()))
            .collect();
        records.extend(records_from_graph_edges(&edges)?);
    }
    normalize_receipt_records(records)
}

fn graph_queries_for_outputs(store_prefix: &str, outputs: &[String]) -> Vec<String> {
    let mut queries = BTreeSet::new();
    for output in outputs {
        queries.insert(output.clone());
        if let Some(stripped) = output.strip_prefix(&format!("{store_prefix}/")) {
            queries.insert(stripped.to_string());
        }
    }
    queries.into_iter().collect()
}

fn records_from_graph_nodes(
    nodes: &[&crate::semantic_graph::SemanticNode],
    source_records: &BTreeMap<String, crate::source_bundle::SourceRecord>,
) -> Result<Vec<ReceiptRecord>, RunError> {
    let mut records = Vec::with_capacity(nodes.len());
    for node in nodes {
        if let Some(record) = source_ref_from_source_state(node, source_records)? {
            records.push(record);
            continue;
        }
        if let Some(kind) = receipt_kind_for_graph_node(&node.kind)
            && let Some(digest) = &node.digest
        {
            records.push(graph_node_record(kind, node, digest)?);
        }
    }
    Ok(records)
}

fn source_ref_from_source_state(
    node: &crate::semantic_graph::SemanticNode,
    source_records: &BTreeMap<String, crate::source_bundle::SourceRecord>,
) -> Result<Option<ReceiptRecord>, RunError> {
    if node.kind != crate::semantic_graph::SemanticNodeKind::SourceTree {
        return Ok(None);
    }
    let Some(source) = source_records.get(&node.id) else {
        return Ok(None);
    };
    let digest = format!("{BLAKE3_DIGEST_PREFIX}{}", source.content_blake3);
    let mut metadata = BTreeMap::new();
    metadata.insert("source_kind".to_string(), format!("{:?}", source.kind));
    metadata.insert("source_payload_bytes".to_string(), source.payload_bytes.to_string());
    metadata.insert("source_file_count".to_string(), source.files.len().to_string());
    Ok(Some(ReceiptRecord {
        kind: ReceiptRecordKind::SourceRef,
        identity: source.identity.clone(),
        digest,
        metadata,
    }))
}

fn receipt_kind_for_graph_node(kind: &crate::semantic_graph::SemanticNodeKind) -> Option<ReceiptRecordKind> {
    match kind {
        crate::semantic_graph::SemanticNodeKind::SourceTree => Some(ReceiptRecordKind::SourceRef),
        crate::semantic_graph::SemanticNodeKind::Recipe => Some(ReceiptRecordKind::ActionRef),
        crate::semantic_graph::SemanticNodeKind::SandboxProfile => Some(ReceiptRecordKind::SandboxReport),
        crate::semantic_graph::SemanticNodeKind::Provider => Some(ReceiptRecordKind::TrustBasis),
        _ => None,
    }
}

fn graph_node_record(
    kind: ReceiptRecordKind,
    node: &crate::semantic_graph::SemanticNode,
    digest: &str,
) -> Result<ReceiptRecord, RunError> {
    let mut metadata = node.metadata.clone();
    metadata.insert("semantic_node_kind".to_string(), node.kind.to_string());
    Ok(ReceiptRecord {
        kind,
        identity: node.id.clone(),
        digest: digest.to_string(),
        metadata,
    })
}

fn records_from_graph_edges(edges: &[&crate::semantic_graph::SemanticEdge]) -> Result<Vec<ReceiptRecord>, RunError> {
    let mut records = Vec::with_capacity(edges.len());
    for edge in edges {
        records.push(ReceiptRecord {
            kind: ReceiptRecordKind::SemanticGraphEdge,
            identity: semantic_edge_identity(edge),
            digest: blake3_digest_for_json(edge)?,
            metadata: edge.metadata.clone(),
        });
    }
    Ok(records)
}

fn semantic_edge_identity(edge: &crate::semantic_graph::SemanticEdge) -> String {
    format!("{}:{}->{}", edge.kind, edge.from, edge.to)
}

fn read_source_records_by_identity(
    state_dir: &Path,
) -> Result<BTreeMap<String, crate::source_bundle::SourceRecord>, RunError> {
    let records_dir = state_dir.join(SOURCE_STATE_DIR).join(SOURCE_RECORDS_DIR);
    if !records_dir.is_dir() {
        return Ok(BTreeMap::new());
    }
    let entries = sorted_json_files(&records_dir)?;
    let entry_count = entries.len();
    let mut records = BTreeMap::new();
    for entry in entries {
        let bytes = fs::read(&entry)
            .map_err(|err| RunError::Internal(format!("reading source record {}: {err}", entry.display())))?;
        let record = serde_json::from_slice::<crate::source_bundle::SourceRecord>(&bytes)
            .map_err(|err| RunError::Internal(format!("parsing source record {}: {err}", entry.display())))?;
        if records.len() >= entry_count {
            return Err(RunError::Internal("source receipt records exceeded directory entries".to_string()));
        }
        if let Some(existing) = records.insert(record.identity.clone(), record.clone())
            && existing != record
        {
            return Err(RunError::Internal(format!(
                "conflicting source records for receipt source-ref {}",
                record.identity
            )));
        }
    }
    debug_assert!(records.len() <= entry_count);
    debug_assert!(records.len() <= MAX_RECEIPT_RECORDS);
    Ok(records)
}

fn sorted_json_files(dir: &Path) -> Result<Vec<PathBuf>, RunError> {
    let mut paths = Vec::with_capacity(MAX_RECEIPT_RECORDS);
    for entry in fs::read_dir(dir).map_err(|err| RunError::Internal(format!("reading {}: {err}", dir.display())))? {
        let path = entry.map_err(|err| RunError::Internal(format!("reading {} entry: {err}", dir.display())))?.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
            if paths.len() >= MAX_RECEIPT_RECORDS {
                return Err(RunError::Internal(format!("source record file count exceeds {MAX_RECEIPT_RECORDS}")));
            }
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

fn insert_joined_metadata(metadata: &mut BTreeMap<String, String>, key: &str, values: impl Iterator<Item = String>) {
    let joined = joined_sorted(values);
    if !joined.is_empty() {
        metadata.insert(key.to_string(), joined);
    }
}

fn joined_sorted(values: impl Iterator<Item = String>) -> String {
    values.collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(",")
}

pub fn render_json(value: &impl Serialize) -> Result<String, RunError> {
    serde_json::to_string_pretty(value)
        .map_err(|err| RunError::Internal(format!("serializing receipt bundle report: {err}")))
}

pub fn cmd_receipt(
    action: crate::ReceiptAction,
    state_dir: &Path,
    store_prefix: &str,
    json_output: bool,
) -> Result<(), RunError> {
    let crate::ReceiptAction::Bundle { action } = action;
    let plan = receipt_effect_plan(&action, store_prefix)?;
    let mut progress = ReceiptProgress {
        observations: Vec::with_capacity(plan.effects.len()),
        plan,
    };
    let port = LocalReceiptPort;
    let now_unix_s = progress.step("receipt-clock", EffectKind::ReadClock, port.read_clock())?;
    let context = receipt_command_context(state_dir, store_prefix, json_output, now_unix_s);
    cmd_receipt_bundle(action, context, &mut progress, &port)
}

fn receipt_spec<'a>(effect_id: &'static str, kind: EffectKind) -> EffectSpec<'a> {
    EffectSpec {
        effect_id,
        kind,
        limit: EffectMeasure::Calls(1),
        expected_output: ExpectedOutput::None,
    }
}

fn receipt_effect_plan(action: &crate::ReceiptBundleAction, store_prefix: &str) -> Result<EffectPlan, RunError> {
    let mut effects = vec![receipt_spec("receipt-clock", EffectKind::ReadClock)];
    let archive_read = EffectSpec {
        effect_id: "read-receipt-archive",
        kind: EffectKind::ReadFiles,
        limit: EffectMeasure::Calls(1),
        expected_output: ExpectedOutput::Identity(store_prefix),
    };
    match action {
        crate::ReceiptBundleAction::Export { outputs, .. } => {
            if !outputs.is_empty() {
                effects.push(receipt_spec("assemble-receipt", EffectKind::StoreAccess));
            }
            effects.extend([
                receipt_spec("publish-receipt", EffectKind::WriteFiles),
                receipt_spec("readback-receipt", EffectKind::ReadFiles),
            ]);
        }
        crate::ReceiptBundleAction::List { .. } => effects.push(receipt_spec("read-receipt", EffectKind::ReadFiles)),
        crate::ReceiptBundleAction::Verify { outputs, archive, .. } => {
            effects.push(receipt_spec("read-receipt", EffectKind::ReadFiles));
            if !outputs.is_empty() {
                if archive.is_some() {
                    effects.push(archive_read);
                }
                effects.push(receipt_spec("verify-receipt", EffectKind::StoreAccess));
            }
        }
        crate::ReceiptBundleAction::Import { archive, .. } => {
            effects.push(receipt_spec("read-receipt", EffectKind::ReadFiles));
            if archive.is_some() {
                effects.push(archive_read);
            }
            effects.extend([
                receipt_spec("verify-and-import-receipt", EffectKind::StoreAccess),
                receipt_spec("readback-imported-receipt", EffectKind::ReadFiles),
            ]);
        }
    }
    plan_effects(CommandFamily::StoreAdministration, &effects)
        .map_err(|error| RunError::Internal(format!("receipt effect plan: {}", error.code())))
}

struct ReceiptProgress {
    plan: EffectPlan,
    observations: Vec<Observation>,
}

impl ReceiptProgress {
    fn step<T>(&mut self, effect_id: &str, kind: EffectKind, result: Result<T, RunError>) -> Result<T, RunError> {
        let status = if result.is_ok() {
            ObservationStatus::Succeeded
        } else {
            ObservationStatus::Failed
        };
        self.observations.push(Observation {
            effect_id: EffectId(effect_id.to_string()),
            kind,
            status,
            output: EffectOutput::None,
            usage: EffectMeasure::Calls(1),
            diagnostics_code: (status == ObservationStatus::Failed).then(|| "receipt-port-failed".to_string()),
        });
        match result {
            Ok(value) => Ok(value),
            Err(error) => self.stop_unexecuted(error),
        }
    }

    fn archive_read(
        &mut self,
        result: Result<crunch_store::ArchiveListReport, RunError>,
    ) -> Result<crunch_store::ArchiveListReport, RunError> {
        let status = if result.is_ok() {
            ObservationStatus::Succeeded
        } else {
            ObservationStatus::Failed
        };
        let output = result
            .as_ref()
            .map_or(EffectOutput::None, |archive| EffectOutput::Identity(archive.store_prefix.clone()));
        self.observations.push(Observation {
            effect_id: EffectId("read-receipt-archive".to_string()),
            kind: EffectKind::ReadFiles,
            status,
            output,
            usage: EffectMeasure::Calls(1),
            diagnostics_code: (status == ObservationStatus::Failed).then(|| "receipt-port-failed".to_string()),
        });
        match result {
            Ok(archive) => Ok(archive),
            Err(error) => self.stop_unexecuted(error),
        }
    }

    fn stop_unexecuted<T>(&mut self, error: RunError) -> Result<T, RunError> {
        for remaining in self.plan.effects.iter().skip(self.observations.len()) {
            self.observations.push(Observation {
                effect_id: remaining.effect_id.clone(),
                kind: remaining.kind,
                status: ObservationStatus::Skipped,
                output: EffectOutput::None,
                usage: EffectMeasure::Calls(0),
                diagnostics_code: None,
            });
        }
        match classify_observations(&self.plan, &self.observations) {
            ApplicationOutcome::Failed { .. } => Err(error),
            outcome => Err(RunError::Internal(format!("receipt observations were inconsistent: {outcome:?}"))),
        }
    }

    fn complete(&self) -> Result<(), RunError> {
        match classify_observations(&self.plan, &self.observations) {
            ApplicationOutcome::Completed => Ok(()),
            outcome => Err(RunError::Internal(format!("receipt observations were inconsistent: {outcome:?}"))),
        }
    }
}

trait ReceiptBundlePort {
    fn read_clock(&self) -> Result<u64, RunError>;
    fn assemble(
        &self,
        command: &ReceiptExportCommand,
        context: ReceiptCommandContext<'_>,
    ) -> Result<ReceiptBundle, RunError>;
    fn publish(&self, path: &Path, bundle: &ReceiptBundle) -> Result<(), RunError>;
    fn read_bundle(&self, path: &Path) -> Result<ReceiptBundle, RunError>;
    fn readback_export(&self, path: &Path, bundle: &ReceiptBundle) -> Result<ReceiptBundleReport, RunError>;
    fn read_archive(&self, path: &Path, store_prefix: &str) -> Result<crunch_store::ArchiveListReport, RunError>;
    fn verify(
        &self,
        command: &ReceiptTrustCommand,
        context: ReceiptCommandContext<'_>,
        bundle: &ReceiptBundle,
        trust: &TrustVerificationContext,
        archive: Option<&crunch_store::ArchiveListReport>,
    ) -> Result<ReceiptVerifyReport, RunError>;
    fn import(
        &self,
        command: &ReceiptTrustCommand,
        context: ReceiptCommandContext<'_>,
        bundle: &ReceiptBundle,
        trust: &TrustVerificationContext,
        archive: Option<&crunch_store::ArchiveListReport>,
    ) -> Result<ReceiptImportReport, RunError>;
    fn readback_import(&self, state_dir: &Path, bundle: &ReceiptBundle) -> Result<(), RunError>;
}

struct LocalReceiptPort;

impl ReceiptBundlePort for LocalReceiptPort {
    fn read_clock(&self) -> Result<u64, RunError> {
        crate::unix_time_now_s()
    }

    fn assemble(
        &self,
        command: &ReceiptExportCommand,
        context: ReceiptCommandContext<'_>,
    ) -> Result<ReceiptBundle, RunError> {
        build_from_cli_records(command, context)
    }

    fn publish(&self, path: &Path, bundle: &ReceiptBundle) -> Result<(), RunError> {
        write_receipt_bundle(path, bundle)
    }

    fn read_bundle(&self, path: &Path) -> Result<ReceiptBundle, RunError> {
        read_receipt_bundle(path)
    }

    fn readback_export(&self, path: &Path, bundle: &ReceiptBundle) -> Result<ReceiptBundleReport, RunError> {
        let published = read_receipt_bundle(path)?;
        if published != *bundle {
            return Err(RunError::Internal(format!(
                "receipt bundle publication readback mismatch at {}",
                path.display()
            )));
        }
        validate_receipt_bundle(&published)
    }

    fn read_archive(&self, path: &Path, store_prefix: &str) -> Result<crunch_store::ArchiveListReport, RunError> {
        let archive = read_archive_list_report(path)?;
        require_archive_store_prefix(&archive, store_prefix)?;
        Ok(archive)
    }

    fn verify(
        &self,
        command: &ReceiptTrustCommand,
        context: ReceiptCommandContext<'_>,
        bundle: &ReceiptBundle,
        trust: &TrustVerificationContext,
        archive: Option<&crunch_store::ArchiveListReport>,
    ) -> Result<ReceiptVerifyReport, RunError> {
        verify_trusted_receipt(command, context, bundle, trust, archive)
    }

    fn import(
        &self,
        command: &ReceiptTrustCommand,
        context: ReceiptCommandContext<'_>,
        bundle: &ReceiptBundle,
        trust: &TrustVerificationContext,
        archive: Option<&crunch_store::ArchiveListReport>,
    ) -> Result<ReceiptImportReport, RunError> {
        import_trusted_receipt(command, context, bundle, trust, archive)
    }

    fn readback_import(&self, state_dir: &Path, bundle: &ReceiptBundle) -> Result<(), RunError> {
        let target = state_dir
            .join(RECEIPT_STATE_DIR)
            .join(RECEIPT_RECORDS_DIR)
            .join(format!("{}.json", bundle.bundle_blake3));
        if read_receipt_bundle(&target)? != *bundle
            || plan_semantic_graph_import(bundle, state_dir)?.changed
            || plan_attestation_sidecar_imports(bundle, state_dir, &bundle.store_prefix)?.changed
        {
            return Err(RunError::Internal("receipt bundle import readback mismatch".to_string()));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct ReceiptCommandContext<'a> {
    state_dir: &'a Path,
    store_prefix: &'a str,
    json_output: bool,
    now_unix_s: u64,
}

struct ReceiptExportCommand {
    records: Vec<String>,
    outputs: Vec<String>,
    to: PathBuf,
    policy_hash: String,
    is_strong: bool,
    trusted_public_keys: Vec<String>,
}

struct ReceiptTrustCommand {
    from: PathBuf,
    outputs: Vec<String>,
    policy_hash: Option<String>,
    archive: Option<PathBuf>,
    valid_at_unix_s: Option<u64>,
    revocation_ref: Option<String>,
    revoked_public_key_digests: Vec<String>,
    trusted_public_keys: Vec<String>,
}

fn dispatch_receipt_trust_action(
    action: crate::ReceiptBundleAction,
    context: ReceiptCommandContext<'_>,
    progress: &mut ReceiptProgress,
    port: &impl ReceiptBundlePort,
) -> Result<(), RunError> {
    match action {
        crate::ReceiptBundleAction::Verify {
            from,
            outputs,
            policy_hash,
            archive,
            valid_at_unix_s,
            revocation_ref,
            revoked_public_key_digests,
            trusted_public_keys,
        } => verify_receipt_bundle_command(
            ReceiptTrustCommand {
                from,
                outputs,
                policy_hash,
                archive,
                valid_at_unix_s,
                revocation_ref,
                revoked_public_key_digests,
                trusted_public_keys,
            },
            context,
            progress,
            port,
        ),
        crate::ReceiptBundleAction::Import {
            from,
            outputs,
            policy_hash,
            archive,
            valid_at_unix_s,
            revocation_ref,
            revoked_public_key_digests,
            trusted_public_keys,
        } => import_receipt_bundle_command(
            ReceiptTrustCommand {
                from,
                outputs,
                policy_hash,
                archive,
                valid_at_unix_s,
                revocation_ref,
                revoked_public_key_digests,
                trusted_public_keys,
            },
            context,
            progress,
            port,
        ),
        crate::ReceiptBundleAction::Export { .. } | crate::ReceiptBundleAction::List { .. } => {
            Err(RunError::Internal("unexpected non-trust receipt bundle action".to_string()))
        }
    }
}

fn cmd_receipt_bundle(
    action: crate::ReceiptBundleAction,
    context: ReceiptCommandContext<'_>,
    progress: &mut ReceiptProgress,
    port: &impl ReceiptBundlePort,
) -> Result<(), RunError> {
    match action {
        crate::ReceiptBundleAction::Export {
            records,
            outputs,
            to,
            policy_hash,
            strong,
            trusted_public_keys,
        } => export_receipt_bundle(
            ReceiptExportCommand {
                records,
                outputs,
                to,
                policy_hash,
                is_strong: strong,
                trusted_public_keys,
            },
            context,
            progress,
            port,
        ),
        crate::ReceiptBundleAction::List { from } => list_receipt_bundle(&from, context, progress, port),
        other @ (crate::ReceiptBundleAction::Verify { .. } | crate::ReceiptBundleAction::Import { .. }) => {
            dispatch_receipt_trust_action(other, context, progress, port)
        }
    }
}

fn receipt_command_context<'a>(
    state_dir: &'a Path,
    store_prefix: &'a str,
    json_output: bool,
    now_unix_s: u64,
) -> ReceiptCommandContext<'a> {
    ReceiptCommandContext {
        state_dir,
        store_prefix,
        json_output,
        now_unix_s,
    }
}

fn export_receipt_bundle(
    command: ReceiptExportCommand,
    context: ReceiptCommandContext<'_>,
    progress: &mut ReceiptProgress,
    port: &impl ReceiptBundlePort,
) -> Result<(), RunError> {
    let bundle = if command.outputs.is_empty() {
        port.assemble(&command, context).or_else(|error| progress.stop_unexecuted(error))?
    } else {
        progress.step("assemble-receipt", EffectKind::StoreAccess, port.assemble(&command, context))?
    };
    progress.step("publish-receipt", EffectKind::WriteFiles, port.publish(&command.to, &bundle))?;
    let report =
        progress.step("readback-receipt", EffectKind::ReadFiles, port.readback_export(&command.to, &bundle))?;
    progress.complete()?;
    print_report(&report, context.json_output)
}

fn list_receipt_bundle(
    path: &Path,
    context: ReceiptCommandContext<'_>,
    progress: &mut ReceiptProgress,
    port: &impl ReceiptBundlePort,
) -> Result<(), RunError> {
    let bundle = progress.step("read-receipt", EffectKind::ReadFiles, port.read_bundle(path))?;
    let report = validate_receipt_bundle(&bundle)?;
    progress.complete()?;
    print_report(&report, context.json_output)
}

fn receipt_trust_context(
    command: &ReceiptTrustCommand,
    context: ReceiptCommandContext<'_>,
    missing_policy_message: &'static str,
) -> Result<TrustVerificationContext, RunError> {
    let policy_hash =
        command.policy_hash.clone().ok_or_else(|| RunError::Internal(missing_policy_message.to_string()))?;
    Ok(TrustVerificationContext::new(
        policy_hash,
        command.valid_at_unix_s.unwrap_or(context.now_unix_s),
        command.revocation_ref.clone(),
        command.revoked_public_key_digests.clone(),
    )
    .with_trusted_public_keys(parse_trusted_public_keys(&command.trusted_public_keys)?))
}

fn verify_receipt_bundle_command(
    command: ReceiptTrustCommand,
    context: ReceiptCommandContext<'_>,
    progress: &mut ReceiptProgress,
    port: &impl ReceiptBundlePort,
) -> Result<(), RunError> {
    let bundle = progress.step("read-receipt", EffectKind::ReadFiles, port.read_bundle(&command.from))?;
    if command.outputs.is_empty() {
        let report = validate_receipt_bundle(&bundle)?;
        progress.complete()?;
        return print_report(&report, context.json_output);
    }
    let trust = receipt_trust_context(&command, context, "receipt bundle verify --output requires --policy-hash")
        .or_else(|error| progress.stop_unexecuted(error))?;
    let archive = command
        .archive
        .as_deref()
        .map(|path| progress.archive_read(port.read_archive(path, context.store_prefix)))
        .transpose()?;
    let verification = progress.step(
        "verify-receipt",
        EffectKind::StoreAccess,
        port.verify(&command, context, &bundle, &trust, archive.as_ref()),
    )?;
    progress.complete()?;
    print_verify(&verification, context.json_output)
}

fn verify_trusted_receipt(
    command: &ReceiptTrustCommand,
    context: ReceiptCommandContext<'_>,
    bundle: &ReceiptBundle,
    trust: &TrustVerificationContext,
    archive: Option<&crunch_store::ArchiveListReport>,
) -> Result<ReceiptVerifyReport, RunError> {
    if let Some(archive) = archive {
        verify_receipt_bundle_against_archive_report_with_source_state(&ArchiveReceiptVerificationRequest {
            bundle,
            archive,
            state_dir: context.state_dir,
            store_prefix: context.store_prefix,
            context: trust,
            outputs: &command.outputs,
        })
    } else {
        verify_receipt_bundle_against_state_with_context(
            bundle,
            context.state_dir,
            context.store_prefix,
            trust,
            &command.outputs,
        )
    }
}

fn import_receipt_bundle_command(
    command: ReceiptTrustCommand,
    context: ReceiptCommandContext<'_>,
    progress: &mut ReceiptProgress,
    port: &impl ReceiptBundlePort,
) -> Result<(), RunError> {
    let bundle = progress.step("read-receipt", EffectKind::ReadFiles, port.read_bundle(&command.from))?;
    if command.outputs.is_empty() {
        return progress.stop_unexecuted(RunError::Internal("receipt bundle import requires --output".to_string()));
    }
    let trust = receipt_trust_context(&command, context, "receipt bundle import requires --policy-hash")
        .or_else(|error| progress.stop_unexecuted(error))?;
    let archive = command
        .archive
        .as_deref()
        .map(|path| progress.archive_read(port.read_archive(path, context.store_prefix)))
        .transpose()?;
    let outcome = progress.step(
        "verify-and-import-receipt",
        EffectKind::StoreAccess,
        port.import(&command, context, &bundle, &trust, archive.as_ref()),
    )?;
    progress.step(
        "readback-imported-receipt",
        EffectKind::ReadFiles,
        port.readback_import(context.state_dir, &bundle),
    )?;
    progress.complete()?;
    print_import(&outcome, context.json_output)
}

fn import_trusted_receipt(
    command: &ReceiptTrustCommand,
    context: ReceiptCommandContext<'_>,
    bundle: &ReceiptBundle,
    trust: &TrustVerificationContext,
    archive: Option<&crunch_store::ArchiveListReport>,
) -> Result<ReceiptImportReport, RunError> {
    if let Some(archive) = archive {
        import_verified_receipt_bundle_from_archive_report(ArchiveReceiptVerificationRequest {
            bundle,
            archive,
            state_dir: context.state_dir,
            store_prefix: context.store_prefix,
            context: trust,
            outputs: &command.outputs,
        })
    } else {
        import_verified_receipt_bundle(bundle, context.state_dir, context.store_prefix, trust, &command.outputs)
    }
}

fn read_archive_list_report(path: &Path) -> Result<crunch_store::ArchiveListReport, RunError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("creating archive reader runtime: {err}")))?;
    runtime.block_on(read_archive_list_report_async(path.to_path_buf()))
}

async fn read_archive_list_report_async(path: PathBuf) -> Result<crunch_store::ArchiveListReport, RunError> {
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|err| RunError::Internal(format!("opening archive {}: {err}", path.display())))?;
    let mut reader = tokio::io::BufReader::new(file);
    crunch_store::list_store_archive(&mut reader)
        .await
        .map_err(|err| RunError::Internal(format!("listing archive {}: {err}", path.display())))
}

fn parse_trusted_public_keys(raw_keys: &[String]) -> Result<Vec<nix_compat::narinfo::VerifyingKey>, RunError> {
    let mut keys = Vec::with_capacity(raw_keys.len());
    for raw_key in raw_keys {
        let key = nix_compat::narinfo::VerifyingKey::parse(raw_key)
            .map_err(|err| RunError::Internal(format!("invalid receipt trusted public key '{raw_key}': {err}")))?;
        keys.push(key);
    }
    Ok(keys)
}

fn build_from_cli_records(
    command: &ReceiptExportCommand,
    context: ReceiptCommandContext<'_>,
) -> Result<ReceiptBundle, RunError> {
    let specs = command
        .records
        .iter()
        .map(|record| parse_receipt_record_spec(record))
        .collect::<Result<Vec<_>, _>>()?;
    let mut gathered = specs.iter().map(record_from_spec).collect::<Vec<_>>();
    gathered.extend(gather_receipt_records_from_state(context.state_dir, context.store_prefix, &command.outputs)?);
    let claim = if command.is_strong {
        ClaimStrengthRequest::StrongActionCorrectness
    } else {
        ClaimStrengthRequest::Diagnostic
    };
    let mut bundle = build_receipt_bundle_from_records(gathered, context.store_prefix, &command.policy_hash, claim)?;
    bundle.trust_snapshot.public_key_digests = trusted_public_key_digests(&command.trusted_public_keys)?;
    refresh_bundle_digest_for_trust_snapshot(&mut bundle)?;
    Ok(bundle)
}

fn trusted_public_key_digests(raw_keys: &[String]) -> Result<Vec<String>, RunError> {
    let keys = parse_trusted_public_keys(raw_keys)?;
    Ok(keys.iter().map(public_key_digest).collect::<BTreeSet<_>>().into_iter().collect())
}

fn refresh_bundle_digest_for_trust_snapshot(bundle: &mut ReceiptBundle) -> Result<(), RunError> {
    bundle.bundle_blake3 = digest_bundle_without_digest(bundle)?;
    validate_receipt_bundle(bundle)?;
    Ok(())
}

fn print_report(report: &ReceiptBundleReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "format={} store_prefix={} records={} complete={} bundle_blake3={}",
        report.format, report.store_prefix, report.record_count, report.evidence_complete, report.bundle_blake3
    );
    if !report.output_identities.is_empty() {
        println!("outputs={}", report.output_identities.join(","));
    }
    if !report.missing_evidence.is_empty() {
        println!("missing_evidence={:?}", report.missing_evidence);
    }
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_verify(report: &ReceiptVerifyReport, json_output: bool) -> Result<(), RunError> {
    debug_assert!(report.policy_hash_matched);
    debug_assert!(report.trust_window_valid);
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "RECEIPT_VERIFY bundle_blake3={} store_prefix={} outputs={} sources={} signatures={} policy_hash_matched={} trust_window_valid={}",
        report.bundle_blake3,
        report.store_prefix,
        report.output_matches.len(),
        report.source_matches.len(),
        report.signature_matches.len(),
        report.policy_hash_matched,
        report.trust_window_valid
    );
    for output in &report.output_matches {
        println!(
            "OUTPUT_MATCH {} nar_size={} nar_sha256={} digest={}",
            output.identity, output.nar_size_bytes, output.nar_sha256, output.record_digest
        );
    }
    if !report.missing_evidence.is_empty() {
        println!("missing_evidence={:?}", report.missing_evidence);
    }
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_import(report: &ReceiptImportReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "RECEIPT_IMPORT bundle_blake3={} imported={} idempotent={} bundle_imported={} graph_imported={} graph_nodes={} graph_edges={} attestation_sidecars={}",
        report.bundle_blake3,
        report.imported,
        report.idempotent,
        report.bundle_imported,
        report.graph_imported,
        report.graph_nodes_imported,
        report.graph_edges_imported,
        report.attestation_sidecars_imported
    );
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_export_cannot_silently_drop_over_bound_semantic_provenance() {
        let state = tempfile::tempdir().unwrap();
        let mut graph = crate::semantic_graph::SemanticGraph::empty();
        let depth = crate::semantic_graph::QueryLimits::default().depth + 1;
        for index in 0..=depth {
            graph.nodes.push(crate::semantic_graph::SemanticNode {
                id: format!("recipe:{index}"),
                kind: crate::semantic_graph::SemanticNodeKind::Recipe,
                digest: None,
                metadata: BTreeMap::new(),
            });
            if index > 0 {
                graph.edges.push(crate::semantic_graph::SemanticEdge {
                    from: format!("recipe:{}", index - 1),
                    to: format!("recipe:{index}"),
                    kind: crate::semantic_graph::SemanticEdgeKind::DependsOn,
                    metadata: BTreeMap::new(),
                });
            }
        }
        graph.save(&state.path().join(SEMANTIC_GRAPH_FILE)).unwrap();
        let error =
            collect_semantic_graph_records_for_outputs(state.path(), "/mantle/store", &[String::from("recipe:0")])
                .unwrap_err();
        assert!(error.to_string().contains("depth bound"));
    }

    fn complete_specs() -> Vec<ReceiptRecordSpec> {
        [
            ReceiptRecordKind::SourceRef,
            ReceiptRecordKind::ActionRef,
            ReceiptRecordKind::SandboxReport,
            ReceiptRecordKind::NetworkPolicy,
            ReceiptRecordKind::ReferenceScan,
            ReceiptRecordKind::OutputRef,
            ReceiptRecordKind::ArtifactAttestation,
            ReceiptRecordKind::TrustBasis,
            ReceiptRecordKind::Signature,
        ]
        .iter()
        .enumerate()
        .map(|(index, kind)| ReceiptRecordSpec {
            kind: kind.clone(),
            identity: format!("record-{index}"),
            digest: format!("blake3:{:064x}", index + 1),
        })
        .collect()
    }

    #[test]
    fn complete_bundle_supports_strong_claim_classification() {
        let bundle = build_receipt_bundle(
            &complete_specs(),
            "/mantle/store",
            "policy-v1",
            ClaimStrengthRequest::StrongActionCorrectness,
        )
        .unwrap();
        let report = validate_receipt_bundle(&bundle).unwrap();
        assert!(report.evidence_complete);
        assert!(report.missing_evidence.is_empty());
    }

    #[test]
    fn partial_bundle_is_diagnostic_for_strong_claim() {
        let specs = vec![ReceiptRecordSpec {
            kind: ReceiptRecordKind::OutputRef,
            identity: "out".to_string(),
            digest: "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        }];
        let bundle =
            build_receipt_bundle(&specs, "/mantle/store", "policy-v1", ClaimStrengthRequest::StrongActionCorrectness)
                .unwrap();
        let report = validate_receipt_bundle(&bundle).unwrap();
        assert!(!report.evidence_complete);
        assert!(report.missing_evidence.contains(&ReceiptRecordKind::SourceRef));
    }

    #[test]
    fn duplicate_receipt_records_fail_closed() {
        let specs = vec![
            ReceiptRecordSpec {
                kind: ReceiptRecordKind::OutputRef,
                identity: "out".to_string(),
                digest: "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            },
            ReceiptRecordSpec {
                kind: ReceiptRecordKind::OutputRef,
                identity: "out".to_string(),
                digest: "blake3:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            },
        ];
        let err =
            build_receipt_bundle(&specs, "/mantle/store", "policy-v1", ClaimStrengthRequest::Diagnostic).unwrap_err();
        assert!(err.to_string().contains("duplicate receipt record"));
    }

    #[test]
    fn receipt_import_is_idempotent_and_conflict_checked() {
        let temp = tempfile::tempdir().unwrap();
        let bundle =
            build_receipt_bundle(&complete_specs(), "/mantle/store", "policy-v1", ClaimStrengthRequest::Diagnostic)
                .unwrap();
        let first = import_receipt_bundle(&bundle, temp.path()).unwrap();
        assert!(first.imported);
        let second = import_receipt_bundle(&bundle, temp.path()).unwrap();
        assert!(second.idempotent);
    }

    #[test]
    fn malformed_record_spec_is_rejected() {
        let err = parse_receipt_record_spec("output-ref:only-two-parts").unwrap_err();
        assert!(err.to_string().contains("kind:identity:digest"));
    }

    #[test]
    fn pathinfo_and_attestation_state_records_are_gathered_for_output() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let path_info = test_path_info("demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&state_dir, path_info.clone());
        write_artifact_sidecar(&state_dir, "/mantle/store", &path_info.store_path, b"artifact-attestation");

        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let records =
            gather_receipt_records_from_state(&state_dir, "/mantle/store", std::slice::from_ref(&output)).unwrap();

        assert!(records.iter().any(|record| record.kind == ReceiptRecordKind::OutputRef));
        assert!(records.iter().any(|record| record.kind == ReceiptRecordKind::ArtifactAttestation));
        let output_record = records.iter().find(|record| record.kind == ReceiptRecordKind::OutputRef).unwrap();
        assert_eq!(output_record.identity, output);
        assert!(output_record.digest.starts_with(BLAKE3_DIGEST_PREFIX));
        assert_eq!(output_record.metadata.get("nar_size_bytes").map(String::as_str), Some("17"));
        let sidecar = records.iter().find(|record| record.kind == ReceiptRecordKind::ArtifactAttestation).unwrap();
        assert!(sidecar.metadata.contains_key("sidecar_payload_base64"));
    }

    #[test]
    fn graph_and_source_state_records_are_gathered_without_placeholders() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let output = "/mantle/store/11111111111111111111111111111111-demo".to_string();
        write_source_record(&state_dir, "src:demo", &"b".repeat(DIGEST_HEX_CHARS));
        write_semantic_graph(&state_dir, &output);

        let records =
            gather_receipt_records_from_state(&state_dir, "/mantle/store", std::slice::from_ref(&output)).unwrap();

        assert!(records.iter().any(|record| record.kind == ReceiptRecordKind::SourceRef));
        assert!(records.iter().any(|record| record.kind == ReceiptRecordKind::ActionRef));
        assert!(records.iter().any(|record| record.kind == ReceiptRecordKind::SandboxReport));
        assert!(records.iter().any(|record| record.kind == ReceiptRecordKind::SemanticGraphEdge));
        let source = records.iter().find(|record| record.kind == ReceiptRecordKind::SourceRef).unwrap();
        assert_eq!(source.identity, "src:demo");
        assert_eq!(source.digest, format!("{BLAKE3_DIGEST_PREFIX}{}", "b".repeat(DIGEST_HEX_CHARS)));
    }

    #[test]
    fn matching_local_output_verifies_against_policy_and_pathinfo() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let path_info = test_path_info("verify-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&state_dir, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = bundle_for_state_output(&state_dir, &output, "policy-v1");

        let report = verify_receipt_bundle_against_state(
            &bundle,
            &state_dir,
            "/mantle/store",
            "policy-v1",
            std::slice::from_ref(&output),
        )
        .unwrap();

        assert!(report.policy_hash_matched);
        assert_eq!(report.output_matches.len(), 1);
        assert_eq!(report.output_matches[0].identity, output);
        assert_eq!(report.output_matches[0].nar_size_bytes, TEST_NAR_SIZE_BYTES);
    }

    #[test]
    fn trusted_public_key_verifies_pathinfo_signature_and_snapshot_digest() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let keypair = test_keypair();
        let verifying_key = keypair.verifying_key.clone();
        let mut path_info = test_path_info("signed-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        sign_pathinfo(&mut path_info, "/mantle/store", &keypair);
        write_pathinfo_db(&state_dir, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let mut bundle = bundle_for_state_output(&state_dir, &output, "policy-v1");
        bundle.trust_snapshot.public_key_digests = vec![public_key_digest(&verifying_key)];
        refresh_bundle_digest(&mut bundle);
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S)
            .with_trusted_public_keys(vec![verifying_key.clone()]);

        let report = verify_receipt_bundle_against_state_with_context(
            &bundle,
            &state_dir,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap();

        assert_eq!(report.signature_matches.len(), 1);
        assert_eq!(report.signature_matches[0].trusted_signature_count, 1);
        assert_eq!(report.signature_matches[0].trusted_public_key_digests, vec![public_key_digest(&verifying_key)]);
        assert!(bundle.records.iter().any(|record| record.kind == ReceiptRecordKind::Signature));
    }

    #[test]
    fn same_name_different_key_rejects_trusted_signature_replay() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let keypair = test_keypair();
        let verifying_key = keypair.verifying_key.clone();
        let mut path_info = test_path_info("wrong-key-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        sign_pathinfo(&mut path_info, "/mantle/store", &keypair);
        write_pathinfo_db(&state_dir, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let mut bundle = bundle_for_state_output(&state_dir, &output, "policy-v1");
        bundle.trust_snapshot.public_key_digests = vec![public_key_digest(&verifying_key)];
        refresh_bundle_digest(&mut bundle);
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S)
            .with_trusted_public_keys(vec![wrong_verifying_key_same_name()]);

        let err = verify_receipt_bundle_against_state_with_context(
            &bundle,
            &state_dir,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("public key digests did not match"));
    }

    #[test]
    fn trusted_signature_verification_rejects_unsigned_output() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let verifying_key = test_keypair().verifying_key;
        let path_info = test_path_info("unsigned-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&state_dir, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let mut bundle = bundle_for_state_output(&state_dir, &output, "policy-v1");
        bundle.trust_snapshot.public_key_digests = vec![public_key_digest(&verifying_key)];
        refresh_bundle_digest(&mut bundle);
        let context =
            verification_context("policy-v1", TEST_VALID_AT_UNIX_S).with_trusted_public_keys(vec![verifying_key]);

        let err = verify_receipt_bundle_against_state_with_context(
            &bundle,
            &state_dir,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("has no signatures"));
    }

    #[test]
    fn verified_import_persists_embedded_attestation_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let import_state = temp.path().join("import-state");
        let path_info = test_path_info("sidecar-import-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&bundle_state, path_info.clone());
        write_pathinfo_db(&import_state, path_info.clone());
        write_artifact_sidecar(&bundle_state, "/mantle/store", &path_info.store_path, b"artifact-attestation");
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = bundle_for_state_output(&bundle_state, &output, "policy-v1");
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S);

        let report = import_verified_receipt_bundle(
            &bundle,
            &import_state,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap();

        let imported_path =
            crunch_store::artifact_attestation_file_path(&import_state, "/mantle/store", &path_info.store_path);
        assert_eq!(report.attestation_sidecars_imported, 1);
        assert_eq!(fs::read(imported_path).unwrap(), b"artifact-attestation");
    }

    #[test]
    fn attestation_sidecar_conflict_rejects_verified_import() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let import_state = temp.path().join("import-state");
        let path_info = test_path_info("sidecar-conflict-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&bundle_state, path_info.clone());
        write_pathinfo_db(&import_state, path_info.clone());
        write_artifact_sidecar(&bundle_state, "/mantle/store", &path_info.store_path, b"artifact-attestation");
        write_artifact_sidecar(&import_state, "/mantle/store", &path_info.store_path, b"different-attestation");
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = bundle_for_state_output(&bundle_state, &output, "policy-v1");
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S);

        let err = import_verified_receipt_bundle(
            &bundle,
            &import_state,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("attestation sidecar conflict"));
        assert!(!receipt_bundle_state_file(&import_state, &bundle).exists());
    }

    #[test]
    fn cli_bundle_export_list_verify_import_covers_human_and_json_paths() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let import_state = temp.path().join("import-state");
        let bundle_path = temp.path().join("receipt-bundle.json");
        let keypair = test_keypair();
        let verifying_key = keypair.verifying_key.clone();
        let verifying_key_token = verifying_key.to_string();
        let mut path_info = test_path_info("cli-sidecar-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        sign_pathinfo(&mut path_info, "/mantle/store", &keypair);
        write_pathinfo_db(&bundle_state, path_info.clone());
        write_pathinfo_db(&import_state, path_info.clone());
        write_artifact_sidecar(&bundle_state, "/mantle/store", &path_info.store_path, b"artifact-attestation");
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");

        cmd_receipt(
            crate::ReceiptAction::Bundle {
                action: crate::ReceiptBundleAction::Export {
                    records: Vec::new(),
                    outputs: vec![output.clone()],
                    to: bundle_path.clone(),
                    policy_hash: "policy-v1".to_string(),
                    strong: false,
                    trusted_public_keys: vec![verifying_key_token.clone()],
                },
            },
            &bundle_state,
            "/mantle/store",
            false,
        )
        .unwrap();
        let bundle = read_receipt_bundle(&bundle_path).unwrap();
        assert_eq!(bundle.trust_snapshot.public_key_digests, vec![public_key_digest(&verifying_key)]);
        assert!(bundle.records.iter().any(|record| record.kind == ReceiptRecordKind::ArtifactAttestation));

        cmd_receipt(
            crate::ReceiptAction::Bundle {
                action: crate::ReceiptBundleAction::List {
                    from: bundle_path.clone(),
                },
            },
            &import_state,
            "/mantle/store",
            true,
        )
        .unwrap();
        cmd_receipt(
            crate::ReceiptAction::Bundle {
                action: crate::ReceiptBundleAction::Verify {
                    from: bundle_path.clone(),
                    outputs: vec![output.clone()],
                    policy_hash: Some("policy-v1".to_string()),
                    archive: None,
                    valid_at_unix_s: Some(TEST_VALID_AT_UNIX_S),
                    revocation_ref: None,
                    revoked_public_key_digests: Vec::new(),
                    trusted_public_keys: vec![verifying_key_token.clone()],
                },
            },
            &import_state,
            "/mantle/store",
            true,
        )
        .unwrap();
        cmd_receipt(
            crate::ReceiptAction::Bundle {
                action: crate::ReceiptBundleAction::Import {
                    from: bundle_path.clone(),
                    outputs: vec![output.clone()],
                    policy_hash: Some("policy-v1".to_string()),
                    archive: None,
                    valid_at_unix_s: Some(TEST_VALID_AT_UNIX_S),
                    revocation_ref: None,
                    revoked_public_key_digests: Vec::new(),
                    trusted_public_keys: vec![verifying_key_token],
                },
            },
            &import_state,
            "/mantle/store",
            false,
        )
        .unwrap();

        let imported_sidecar =
            crunch_store::artifact_attestation_file_path(&import_state, "/mantle/store", &path_info.store_path);
        assert_eq!(fs::read(imported_sidecar).unwrap(), b"artifact-attestation");
        assert!(receipt_bundle_state_file(&import_state, &bundle).exists());
    }

    #[test]
    fn archive_read_failure_blocks_receipt_import_before_publication() {
        let temp = tempfile::tempdir().unwrap();
        let source_state = temp.path().join("source");
        let destination_state = temp.path().join("destination");
        let bundle_path = temp.path().join("receipt.json");
        let archive_path = temp.path().join("input.archive");
        let path_info = test_path_info("archive-failed-read", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&source_state, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = bundle_for_state_output(&source_state, &output, "policy-v1");
        write_receipt_bundle(&bundle_path, &bundle).unwrap();
        let import = || crate::ReceiptAction::Bundle {
            action: crate::ReceiptBundleAction::Import {
                from: bundle_path.clone(),
                outputs: vec![output.clone()],
                policy_hash: Some("policy-v1".to_string()),
                archive: Some(archive_path.clone()),
                valid_at_unix_s: Some(TEST_VALID_AT_UNIX_S),
                revocation_ref: None,
                revoked_public_key_digests: Vec::new(),
                trusted_public_keys: Vec::new(),
            },
        };

        assert!(cmd_receipt(import(), &destination_state, "/mantle/store", true).is_err());
        assert!(!receipt_bundle_state_file(&destination_state, &bundle).exists());

        fs::write(&archive_path, b"not a mantle archive").unwrap();
        assert!(cmd_receipt(import(), &destination_state, "/mantle/store", true).is_err());
        assert!(!receipt_bundle_state_file(&destination_state, &bundle).exists());
    }

    #[test]
    fn receipt_publication_readback_rejects_a_different_persisted_bundle() {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("receipt.json");
        let intended =
            build_receipt_bundle(&complete_specs(), "/mantle/store", "policy-v1", ClaimStrengthRequest::Diagnostic)
                .unwrap();
        let different =
            build_receipt_bundle(&complete_specs(), "/mantle/store", "policy-v2", ClaimStrengthRequest::Diagnostic)
                .unwrap();
        write_receipt_bundle(&destination, &different).unwrap();

        assert!(LocalReceiptPort.readback_export(&destination, &intended).is_err());
        assert_eq!(read_receipt_bundle(&destination).unwrap(), different);
    }

    #[test]
    fn receipt_import_readback_rejects_a_missing_published_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let source_state = temp.path().join("source-state");
        let destination_state = temp.path().join("destination-state");
        let path_info = test_path_info("readback-sidecar", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&source_state, path_info.clone());
        write_artifact_sidecar(&source_state, "/mantle/store", &path_info.store_path, b"artifact-attestation");
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = bundle_for_state_output(&source_state, &output, "policy-v1");
        import_receipt_bundle(&bundle, &destination_state).unwrap();
        let sidecar =
            crunch_store::artifact_attestation_file_path(&destination_state, "/mantle/store", &path_info.store_path);
        assert!(LocalReceiptPort.readback_import(&destination_state, &bundle).is_ok());
        fs::remove_file(sidecar).unwrap();

        assert!(LocalReceiptPort.readback_import(&destination_state, &bundle).is_err());
    }

    #[test]
    fn cli_bundle_import_conflict_reports_before_persisting_bundle() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let import_state = temp.path().join("import-state");
        let bundle_path = temp.path().join("receipt-bundle.json");
        let path_info = test_path_info("cli-conflict-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&bundle_state, path_info.clone());
        write_pathinfo_db(&import_state, path_info.clone());
        write_artifact_sidecar(&bundle_state, "/mantle/store", &path_info.store_path, b"artifact-attestation");
        write_artifact_sidecar(&import_state, "/mantle/store", &path_info.store_path, b"conflicting-attestation");
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        cmd_receipt(
            crate::ReceiptAction::Bundle {
                action: crate::ReceiptBundleAction::Export {
                    records: Vec::new(),
                    outputs: vec![output.clone()],
                    to: bundle_path.clone(),
                    policy_hash: "policy-v1".to_string(),
                    strong: false,
                    trusted_public_keys: Vec::new(),
                },
            },
            &bundle_state,
            "/mantle/store",
            true,
        )
        .unwrap();
        let bundle = read_receipt_bundle(&bundle_path).unwrap();

        let err = cmd_receipt(
            crate::ReceiptAction::Bundle {
                action: crate::ReceiptBundleAction::Import {
                    from: bundle_path,
                    outputs: vec![output],
                    policy_hash: Some("policy-v1".to_string()),
                    archive: None,
                    valid_at_unix_s: Some(TEST_VALID_AT_UNIX_S),
                    revocation_ref: None,
                    revoked_public_key_digests: Vec::new(),
                    trusted_public_keys: Vec::new(),
                },
            },
            &import_state,
            "/mantle/store",
            true,
        )
        .unwrap_err();

        assert!(err.to_string().contains("attestation sidecar conflict"));
        assert!(!receipt_bundle_state_file(&import_state, &bundle).exists());
    }

    #[test]
    fn wrong_store_prefix_rejects_output_verification() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let path_info = test_path_info("prefix-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&state_dir, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = bundle_for_state_output(&state_dir, &output, "policy-v1");

        let err = verify_receipt_bundle_against_state(
            &bundle,
            &state_dir,
            "/other/store",
            "policy-v1",
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("store prefix mismatch"));
    }

    #[test]
    fn stale_local_output_digest_rejects_output_verification() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let verify_state = temp.path().join("verify-state");
        let original = test_path_info("stale-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        let stale = test_path_info("stale-demo", TEST_STORE_DIGEST_BYTE, TEST_STALE_NAR_HASH_BYTE);
        write_pathinfo_db(&bundle_state, original.clone());
        write_pathinfo_db(&verify_state, stale.clone());
        let output = original.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = bundle_for_state_output(&bundle_state, &output, "policy-v1");

        let err = verify_receipt_bundle_against_state(
            &bundle,
            &verify_state,
            "/mantle/store",
            "policy-v1",
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("output-ref digest mismatch"));
    }

    #[test]
    fn missing_output_ref_rejects_output_verification() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let path_info = test_path_info("missing-ref-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&state_dir, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = build_receipt_bundle(
            &[ReceiptRecordSpec {
                kind: ReceiptRecordKind::ActionRef,
                identity: "recipe:demo".to_string(),
                digest: format!("{BLAKE3_DIGEST_PREFIX}{}", "d".repeat(DIGEST_HEX_CHARS)),
            }],
            "/mantle/store",
            "policy-v1",
            ClaimStrengthRequest::Diagnostic,
        )
        .unwrap();

        let err = verify_receipt_bundle_against_state(
            &bundle,
            &state_dir,
            "/mantle/store",
            "policy-v1",
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("missing output-ref evidence"));
    }

    #[test]
    fn policy_hash_mismatch_rejects_output_verification() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let path_info = test_path_info("policy-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&state_dir, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = bundle_for_state_output(&state_dir, &output, "policy-v1");

        let err = verify_receipt_bundle_against_state(
            &bundle,
            &state_dir,
            "/mantle/store",
            "policy-v2",
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("policy hash mismatch"));
    }

    #[test]
    fn archive_verified_import_persists_graph_evidence_for_why() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let import_state = temp.path().join("import-state");
        let path_info = test_path_info("archive-why-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&bundle_state, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        write_source_record(&bundle_state, "src:demo", &"b".repeat(DIGEST_HEX_CHARS));
        write_source_record(&import_state, "src:demo", &"b".repeat(DIGEST_HEX_CHARS));
        write_semantic_graph(&bundle_state, &output);
        let bundle = bundle_for_state_output(&bundle_state, &output, "policy-v1");
        let archive = archive_report_for_pathinfo(&path_info, "/mantle/store");
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S);

        let report = import_verified_receipt_bundle_from_archive_report(ArchiveReceiptVerificationRequest {
            bundle: &bundle,
            archive: &archive,
            state_dir: &import_state,
            store_prefix: "/mantle/store",
            context: &context,
            outputs: std::slice::from_ref(&output),
        })
        .unwrap();

        assert!(report.imported);
        assert!(report.graph_imported);
        let graph = crate::semantic_graph::SemanticGraph::load(&import_state.join(SEMANTIC_GRAPH_FILE)).unwrap();
        let why = graph.why(&output).unwrap();
        assert_eq!(why.producing_recipe.unwrap().id, "recipe:demo");
        assert_eq!(why.sources[0].id, "src:demo");
    }

    #[test]
    fn archive_import_without_graph_keeps_why_incomplete() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let import_state = temp.path().join("import-state");
        let path_info = test_path_info("archive-incomplete-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&bundle_state, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = bundle_for_state_output(&bundle_state, &output, "policy-v1");
        let archive = archive_report_for_pathinfo(&path_info, "/mantle/store");
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S);

        import_verified_receipt_bundle_from_archive_report(ArchiveReceiptVerificationRequest {
            bundle: &bundle,
            archive: &archive,
            state_dir: &import_state,
            store_prefix: "/mantle/store",
            context: &context,
            outputs: std::slice::from_ref(&output),
        })
        .unwrap();

        let graph = crate::semantic_graph::SemanticGraph::load(&import_state.join(SEMANTIC_GRAPH_FILE)).unwrap();
        let err = graph.why(&output).unwrap_err();
        assert!(err.to_string().contains("producing recipe edge"));
    }

    #[test]
    fn archive_output_facts_verify_without_local_pathinfo() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let path_info = test_path_info("archive-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&bundle_state, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = bundle_for_state_output(&bundle_state, &output, "policy-v1");
        let archive = archive_report_for_pathinfo(&path_info, "/mantle/store");
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S);

        let report = verify_receipt_bundle_against_archive_report(
            &bundle,
            &archive,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap();

        assert_eq!(report.output_matches.len(), 1);
        assert_eq!(report.output_matches[0].identity, output);
        assert_eq!(report.output_matches[0].nar_size_bytes, TEST_NAR_SIZE_BYTES);
    }

    #[test]
    fn stale_archive_output_fact_rejects_verification() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let original = test_path_info("archive-stale-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        let stale = test_path_info("archive-stale-demo", TEST_STORE_DIGEST_BYTE, TEST_STALE_NAR_HASH_BYTE);
        write_pathinfo_db(&bundle_state, original.clone());
        let output = original.store_path.to_absolute_path_with_prefix("/mantle/store");
        let bundle = bundle_for_state_output(&bundle_state, &output, "policy-v1");
        let archive = archive_report_for_pathinfo(&stale, "/mantle/store");
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S);

        let err = verify_receipt_bundle_against_archive_report(
            &bundle,
            &archive,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("output-ref digest mismatch"));
    }

    #[test]
    fn missing_source_state_rejects_source_ref_verification() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let verify_state = temp.path().join("verify-state");
        let path_info = test_path_info("source-missing-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&bundle_state, path_info.clone());
        write_pathinfo_db(&verify_state, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        write_source_record(&bundle_state, "src:demo", &"b".repeat(DIGEST_HEX_CHARS));
        write_semantic_graph(&bundle_state, &output);
        let bundle = bundle_for_state_output(&bundle_state, &output, "policy-v1");
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S);

        let err = verify_receipt_bundle_against_state_with_context(
            &bundle,
            &verify_state,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("missing source record"));
    }

    #[test]
    fn expired_trust_snapshot_rejects_output_verification() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let path_info = test_path_info("expired-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&state_dir, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let mut bundle = bundle_for_state_output(&state_dir, &output, "policy-v1");
        bundle.trust_snapshot.valid_before_unix_s = TEST_EXPIRED_BEFORE_UNIX_S;
        refresh_bundle_digest(&mut bundle);
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S);

        let err = verify_receipt_bundle_against_state_with_context(
            &bundle,
            &state_dir,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("expired"));
    }

    #[test]
    fn revoked_public_key_rejects_output_verification() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let path_info = test_path_info("revoked-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&state_dir, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        let revoked = format!("{BLAKE3_DIGEST_PREFIX}{}", "e".repeat(DIGEST_HEX_CHARS));
        let mut bundle = bundle_for_state_output(&state_dir, &output, "policy-v1");
        bundle.trust_snapshot.public_key_digests = vec![revoked.clone()];
        bundle.trust_snapshot.revocation_ref = Some(TEST_REVOCATION_REF.to_string());
        refresh_bundle_digest(&mut bundle);
        let context = TrustVerificationContext::new(
            "policy-v1".to_string(),
            TEST_VALID_AT_UNIX_S,
            Some(TEST_REVOCATION_REF.to_string()),
            vec![revoked],
        );

        let err = verify_receipt_bundle_against_state_with_context(
            &bundle,
            &state_dir,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("revoked"));
    }

    #[test]
    fn verified_import_persists_graph_evidence_for_why() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let import_state = temp.path().join("import-state");
        let path_info = test_path_info("graph-import-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&bundle_state, path_info.clone());
        write_pathinfo_db(&import_state, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        write_source_record(&bundle_state, "src:demo", &"b".repeat(DIGEST_HEX_CHARS));
        write_source_record(&import_state, "src:demo", &"b".repeat(DIGEST_HEX_CHARS));
        write_semantic_graph(&bundle_state, &output);
        let bundle = bundle_for_state_output(&bundle_state, &output, "policy-v1");
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S);

        let report = import_verified_receipt_bundle(
            &bundle,
            &import_state,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap();

        assert!(report.imported);
        assert!(report.graph_imported);
        assert!(report.graph_nodes_imported > 0);
        assert!(report.graph_edges_imported > 0);
        let graph = crate::semantic_graph::SemanticGraph::load(&import_state.join(SEMANTIC_GRAPH_FILE)).unwrap();
        let why = graph.why(&output).unwrap();
        assert_eq!(why.producing_recipe.unwrap().id, "recipe:demo");
        assert_eq!(why.sources[0].id, "src:demo");
    }

    #[test]
    fn conflicting_graph_import_fails_without_persisting_bundle() {
        let temp = tempfile::tempdir().unwrap();
        let bundle_state = temp.path().join("bundle-state");
        let import_state = temp.path().join("import-state");
        let path_info = test_path_info("graph-conflict-demo", TEST_STORE_DIGEST_BYTE, TEST_NAR_HASH_BYTE);
        write_pathinfo_db(&bundle_state, path_info.clone());
        write_pathinfo_db(&import_state, path_info.clone());
        let output = path_info.store_path.to_absolute_path_with_prefix("/mantle/store");
        write_source_record(&bundle_state, "src:demo", &"b".repeat(DIGEST_HEX_CHARS));
        write_source_record(&import_state, "src:demo", &"b".repeat(DIGEST_HEX_CHARS));
        write_semantic_graph(&bundle_state, &output);
        write_conflicting_semantic_node(&import_state, "recipe:demo");
        let bundle = bundle_for_state_output(&bundle_state, &output, "policy-v1");
        let context = verification_context("policy-v1", TEST_VALID_AT_UNIX_S);

        let err = import_verified_receipt_bundle(
            &bundle,
            &import_state,
            "/mantle/store",
            &context,
            std::slice::from_ref(&output),
        )
        .unwrap_err();

        assert!(err.to_string().contains("semantic graph node conflict"));
        assert!(!receipt_bundle_state_file(&import_state, &bundle).exists());
    }

    #[test]
    fn missing_output_state_does_not_fabricate_records() {
        let temp = tempfile::tempdir().unwrap();
        let records = gather_receipt_records_from_state(temp.path(), "/mantle/store", &[
            "/mantle/store/22222222222222222222222222222222-missing".to_string(),
        ])
        .unwrap();
        let err = build_receipt_bundle_from_records(
            records,
            "/mantle/store",
            "policy-v1",
            ClaimStrengthRequest::StrongActionCorrectness,
        )
        .unwrap_err();
        assert!(err.to_string().contains("at least one evidence record"));
    }

    #[test]
    fn embedded_sidecar_digest_mismatch_rejects_bundle() {
        let mut metadata = BTreeMap::new();
        metadata.insert("sidecar_payload_base64".to_string(), data_encoding::BASE64.encode(b"sidecar"));
        let record = ReceiptRecord {
            kind: ReceiptRecordKind::ArtifactAttestation,
            identity: "/mantle/store/11111111111111111111111111111111-demo".to_string(),
            digest: format!("{BLAKE3_DIGEST_PREFIX}{}", "a".repeat(DIGEST_HEX_CHARS)),
            metadata,
        };
        let err = build_receipt_bundle_from_records(
            vec![record],
            "/mantle/store",
            "policy-v1",
            ClaimStrengthRequest::Diagnostic,
        )
        .unwrap_err();
        assert!(err.to_string().contains("embedded sidecar digest mismatch"));
    }

    #[test]
    fn metadata_path_traversal_is_rejected() {
        let mut metadata = BTreeMap::new();
        metadata.insert("sidecar_file".to_string(), "../artifact.json".to_string());
        let record = ReceiptRecord {
            kind: ReceiptRecordKind::ArtifactAttestation,
            identity: "out".to_string(),
            digest: format!("{BLAKE3_DIGEST_PREFIX}{}", "a".repeat(DIGEST_HEX_CHARS)),
            metadata,
        };
        let err = build_receipt_bundle_from_records(
            vec![record],
            "/mantle/store",
            "policy-v1",
            ClaimStrengthRequest::Diagnostic,
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid receipt metadata value"));
    }

    const TEST_STORE_DIGEST_BYTE: u8 = 7;
    const TEST_NAR_HASH_BYTE: u8 = 0x11;
    const TEST_STALE_NAR_HASH_BYTE: u8 = 0x22;
    const TEST_NAR_SIZE_BYTES: u64 = 17;
    const TEST_VALID_AT_UNIX_S: u64 = 100;
    const TEST_EXPIRED_BEFORE_UNIX_S: u64 = 99;
    const TEST_REVOCATION_REF: &str = "revocations:v1";

    fn bundle_for_state_output(state_dir: &Path, output: &str, policy_hash: &str) -> ReceiptBundle {
        let records = gather_receipt_records_from_state(state_dir, "/mantle/store", &[output.to_string()]).unwrap();
        build_receipt_bundle_from_records(records, "/mantle/store", policy_hash, ClaimStrengthRequest::Diagnostic)
            .unwrap()
    }

    fn verification_context(policy_hash: &str, valid_at_unix_s: u64) -> TrustVerificationContext {
        TrustVerificationContext::new(policy_hash.to_string(), valid_at_unix_s, None, Vec::new())
    }

    fn test_keypair() -> crunch_build::KeyPair {
        const TEST_KEYPAIR: &str = "cache.example.com-1:cCta2MEsRNuYCgWYyeRXLyfoFpKhQJKn8gLMeXWAb7vIpRKKo/3JoxJ24OYa3DxT2JVV38KjK/1ywHWuMe2JEw==";
        crunch_build::load_keypair(TEST_KEYPAIR).unwrap()
    }

    fn wrong_verifying_key_same_name() -> nix_compat::narinfo::VerifyingKey {
        nix_compat::narinfo::VerifyingKey::parse("cache.example.com-1:tLAEn+EeaBUJYqEpTd2yeerr7Ic6+0vWe+aXL/vYUpE=")
            .unwrap()
    }

    fn sign_pathinfo(path_info: &mut PathInfo, store_prefix: &str, keypair: &crunch_build::KeyPair) {
        let refs = path_info.references.iter().map(|reference| reference.as_ref()).collect::<Vec<_>>();
        let fingerprint = nix_compat::narinfo::fingerprint_with_store_dir(
            &path_info.store_path.as_ref(),
            &path_info.nar_sha256,
            path_info.nar_size,
            refs.iter(),
            store_prefix,
        );
        path_info.signatures.push(keypair.signing_key.sign(fingerprint.as_bytes()).to_owned());
    }

    fn refresh_bundle_digest(bundle: &mut ReceiptBundle) {
        bundle.bundle_blake3 = digest_bundle_without_digest(bundle).unwrap();
    }

    fn receipt_bundle_state_file(state_dir: &Path, bundle: &ReceiptBundle) -> PathBuf {
        state_dir
            .join(RECEIPT_STATE_DIR)
            .join(RECEIPT_RECORDS_DIR)
            .join(format!("{}.json", bundle.bundle_blake3))
    }

    fn test_store_path(name: &str, digest_byte: u8) -> nix_compat::store_path::StorePath<String> {
        nix_compat::store_path::StorePath::from_name_and_digest_fixed(name, [digest_byte; 20]).unwrap()
    }

    fn archive_report_for_pathinfo(path_info: &PathInfo, store_prefix: &str) -> crunch_store::ArchiveListReport {
        crunch_store::ArchiveListReport {
            store_prefix: store_prefix.to_string(),
            record_count: 1,
            total_payload_bytes: 0,
            compatibility: "test-archive-list".to_string(),
            paths: vec![crunch_store::ArchiveListedPath {
                store_path: path_info.store_path.to_string(),
                nar_size: path_info.nar_size,
                nar_sha256_hex: data_encoding::HEXLOWER.encode(&path_info.nar_sha256),
                references: path_info.references.iter().map(ToString::to_string).collect(),
                signatures: path_info.signatures.iter().map(ToString::to_string).collect(),
                reference_count: u32::try_from(path_info.references.len()).unwrap(),
                signature_count: u32::try_from(path_info.signatures.len()).unwrap(),
                deriver: path_info.deriver.as_ref().map(ToString::to_string),
                ca: path_info.ca.as_ref().map(|ca| format!("{ca:?}")),
                root: true,
                payload_blake3: "a".repeat(DIGEST_HEX_CHARS),
            }],
        }
    }

    fn test_path_info(name: &str, digest_byte: u8, nar_hash_byte: u8) -> PathInfo {
        PathInfo {
            store_path: test_store_path(name, digest_byte),
            node: snix_castore::Node::Symlink {
                target: snix_castore::SymlinkTarget::try_from("target").unwrap(),
            },
            references: Vec::new(),
            nar_size: TEST_NAR_SIZE_BYTES,
            nar_sha256: [nar_hash_byte; 32],
            signatures: Vec::new(),
            deriver: None,
            ca: None,
        }
    }

    fn write_pathinfo_db(state_dir: &Path, path_info: PathInfo) {
        let db_path = state_dir.join(PATHINFO_DB_FILE);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async move {
            let service = RedbPathInfoService::new("receipt-test".to_string(), RedbPathInfoServiceConfig {
                path: Some(db_path),
                cache_size: None,
                read_only: false,
            })
            .await
            .unwrap();
            service.put(path_info).await.unwrap();
        });
    }

    fn write_artifact_sidecar(
        state_dir: &Path,
        store_prefix: &str,
        store_path: &nix_compat::store_path::StorePath<String>,
        bytes: &[u8],
    ) {
        let path = crunch_store::artifact_attestation_file_path(state_dir, store_prefix, store_path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn write_source_record(state_dir: &Path, identity: &str, content_blake3: &str) {
        let record = crate::source_bundle::SourceRecord {
            kind: crate::source_bundle::SourceRecordKind::LocalPath,
            identity: identity.to_string(),
            store_prefix: Some("/mantle/store".to_string()),
            adapter: None,
            metadata: BTreeMap::new(),
            payload_bytes: 0,
            content_blake3: content_blake3.to_string(),
            files: Vec::new(),
            store_path_attestation: None,
        };
        let records_dir = state_dir.join(SOURCE_STATE_DIR).join(SOURCE_RECORDS_DIR);
        fs::create_dir_all(&records_dir).unwrap();
        let rendered = serde_json::to_string_pretty(&record).unwrap();
        fs::write(records_dir.join(format!("{content_blake3}.json")), rendered).unwrap();
    }

    fn write_semantic_graph(state_dir: &Path, output: &str) {
        let node = |id: &str, kind: crate::semantic_graph::SemanticNodeKind| crate::semantic_graph::SemanticNode {
            id: id.to_string(),
            kind,
            digest: Some(format!("{BLAKE3_DIGEST_PREFIX}{}", "c".repeat(DIGEST_HEX_CHARS))),
            metadata: BTreeMap::new(),
        };
        let graph = crate::semantic_graph::SemanticGraph {
            schema: crate::semantic_graph::SEMANTIC_GRAPH_SCHEMA.to_string(),
            inspection: crate::semantic_graph::InspectionFacts::default(),
            nodes: vec![
                node(output, crate::semantic_graph::SemanticNodeKind::StoreOutput),
                node("recipe:demo", crate::semantic_graph::SemanticNodeKind::Recipe),
                node("src:demo", crate::semantic_graph::SemanticNodeKind::SourceTree),
                node("sandbox:demo", crate::semantic_graph::SemanticNodeKind::SandboxProfile),
            ],
            edges: vec![
                semantic_edge(output, "recipe:demo", crate::semantic_graph::SemanticEdgeKind::ProducedBy),
                semantic_edge(output, "src:demo", crate::semantic_graph::SemanticEdgeKind::UsesSource),
                semantic_edge(output, "sandbox:demo", crate::semantic_graph::SemanticEdgeKind::UsesSandbox),
            ],
            aliases: Vec::new(),
        };
        graph.save(&state_dir.join(SEMANTIC_GRAPH_FILE)).unwrap();
    }

    fn write_conflicting_semantic_node(state_dir: &Path, node_id: &str) {
        let graph = crate::semantic_graph::SemanticGraph {
            schema: crate::semantic_graph::SEMANTIC_GRAPH_SCHEMA.to_string(),
            inspection: crate::semantic_graph::InspectionFacts::default(),
            nodes: vec![crate::semantic_graph::SemanticNode {
                id: node_id.to_string(),
                kind: crate::semantic_graph::SemanticNodeKind::Provider,
                digest: Some(format!("{BLAKE3_DIGEST_PREFIX}{}", "f".repeat(DIGEST_HEX_CHARS))),
                metadata: BTreeMap::new(),
            }],
            edges: Vec::new(),
            aliases: Vec::new(),
        };
        graph.save(&state_dir.join(SEMANTIC_GRAPH_FILE)).unwrap();
    }

    fn semantic_edge(
        from: &str,
        to: &str,
        kind: crate::semantic_graph::SemanticEdgeKind,
    ) -> crate::semantic_graph::SemanticEdge {
        crate::semantic_graph::SemanticEdge {
            from: from.to_string(),
            to: to.to_string(),
            kind,
            metadata: BTreeMap::new(),
        }
    }
}
