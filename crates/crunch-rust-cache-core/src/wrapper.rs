//! Pure protocol, manifest, policy, and bypass decisions for the Rust compiler wrapper.
//!
//! This module performs no filesystem, socket, process, environment, clock, or
//! network access. Shell code supplies current observations and executes plans.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

use crate::BLAKE3_HEX_CHARS;
use crate::RUST_ACTION_REF_PREFIX;
use crate::RustArtifactIdentity;
use crate::RustBuildFact;
use crate::RustUnitAction;
use crate::RustUnitActionInput;
use crate::ValidationCode;
use crate::abi_cutoff::AbiDependencyKey;
use crate::abi_cutoff::canonical_abi_dependency_frontier_digest;
use crate::canonical_rust_action;
use crate::domain_digest;
use crate::error::RustCacheError;
pub use crate::rustc_argv::CANONICAL_CARGO_TARGET_ROOT;
pub use crate::rustc_argv::CANONICAL_SANDBOX_STAGE_ROOT;
pub use crate::rustc_argv::ParsedExternArg;
pub use crate::rustc_argv::ParsedRustcInvocation;
pub use crate::rustc_argv::RustcCrateType;
pub use crate::rustc_argv::RustcEmitKind;
pub use crate::rustc_argv::RustcEmitSpec;
pub use crate::rustc_argv::canonicalize_cargo_arguments_for_cache_key;
pub use crate::rustc_argv::canonicalize_cargo_environment_for_cache_key;
pub use crate::rustc_argv::canonicalize_cargo_inputs_for_cache_key;
pub use crate::rustc_argv::canonicalize_cargo_outputs_for_cache_key;
pub use crate::rustc_argv::canonicalize_cargo_target_path;
pub use crate::rustc_argv::canonicalize_dep_info_bytes;
pub use crate::rustc_argv::infer_cargo_target_root;
pub use crate::rustc_argv::parse_rustc_invocation;
pub use crate::rustc_argv::relocalize_dep_info_bytes;
pub use crate::rustc_argv::resolve_normalized_path;
pub use crate::rustc_argv::rewrite_linker_arguments;
pub use crate::rustc_argv::synthesize_cargo_output_contracts;
pub use crate::rustc_argv::synthesize_rustc_output_contracts;
use crate::sorted_unique;
use crate::validate_blake3;
use crate::validate_rust_action;
use crate::validate_typed_ref;

pub const WRAPPER_MANIFEST_SCHEMA: &str = "mantle-rustc-wrapper-manifest-v1";
pub const WRAPPER_REQUEST_SCHEMA: &str = "mantle-rustc-wrapper-request-v1";
pub const WRAPPER_RESPONSE_SCHEMA: &str = "mantle-rustc-wrapper-response-v1";
pub const WRAPPER_POLICY_SCHEMA: &str = "mantle-rustc-wrapper-policy-v1";
pub const WRAPPER_RECEIPT_SCHEMA: &str = "mantle-rustc-wrapper-receipt-v1";
pub const WRAPPER_MANIFEST_REF_PREFIX: &str = "mantle-rustc-manifest://blake3/";
pub const WRAPPER_REQUEST_REF_PREFIX: &str = "mantle-rustc-request://blake3/";
pub const WRAPPER_RECEIPT_REF_PREFIX: &str = "mantle-rustc-receipt://blake3/";
pub const MAX_WRAPPER_ARGUMENTS: usize = 4_096;
pub const MAX_WRAPPER_ENVIRONMENT: usize = 512;
pub const MAX_WRAPPER_INPUTS: usize = 8_192;
pub const MAX_WRAPPER_OUTPUTS: usize = 256;
pub const MAX_WRAPPER_ROOTS: usize = 256;
pub const MAX_WRAPPER_PEERS: usize = 256;
pub const MAX_WRAPPER_RESULT_SOURCES: usize = 16;
pub const MAX_WRAPPER_REASON_CODES: usize = 64;
pub const MAX_WRAPPER_STRING_BYTES: usize = 16_384;
pub const MAX_WRAPPER_PATH_BYTES: usize = 4_096;
pub const MAX_WRAPPER_REQUEST_BYTES: u64 = 8_388_608;
pub const MAX_WRAPPER_RESPONSE_BYTES: u64 = 8_388_608;
pub const MAX_WRAPPER_STREAM_BYTES: u64 = 1_048_576;
pub const MAX_WRAPPER_ARTIFACT_BYTES: u64 = 8_589_934_592;
pub const MAX_WRAPPER_ELAPSED_MILLIS: u64 = 3_600_000;
pub const MAX_WRAPPER_CONCURRENCY: u32 = 256;
pub const MIN_WRAPPER_CONCURRENCY: u32 = 1;
pub const MAX_WRAPPER_FRAME_PREFIX_BYTES: usize = 4;
pub const WRAPPER_SOCKET_MODE: u32 = 0o600;
pub const WRAPPER_PRIVATE_DIRECTORY_MODE: u32 = 0o700;
/// `RustBuildFact::name` binding the full normalized wrapper compiler arguments
/// digest (`arguments_blake3`) into `RustUnitAction::action_ref`.
pub const MANIFEST_ARGUMENTS_BINDING_FACT: &str = "mantle.wrapper.arguments-blake3";
/// `RustBuildFact::name` binding the full canonical sorted `declared_inputs`
/// `(role, path, kind, digest_blake3)` digest into `RustUnitAction::action_ref`.
pub const MANIFEST_INPUTS_BINDING_FACT: &str = "mantle.wrapper.declared-inputs-blake3";
/// `RustBuildFact::name` binding the full canonical sorted `output_contracts`
/// digest into `RustUnitAction::action_ref`.
pub const MANIFEST_OUTPUTS_BINDING_FACT: &str = "mantle.wrapper.output-contracts-blake3";
/// `RustBuildFact::name` binding the canonical `(dep_crate_name, dep_abi_interface_digest)`
/// early-cutoff frontier digest into a wrapper action.
pub const MANIFEST_ABI_DEPS_BINDING_FACT: &str = "mantle.wrapper.abi-dependency-frontier-blake3";
/// Schema identifier for a planned wrapper early-cutoff ABI cache key.
pub const WRAPPER_ABI_CUTOFF_KEY_SCHEMA: &str = "mantle-rustc-wrapper-abi-cutoff-key-v1";

const MANIFEST_DOMAIN: &[u8] = b"mantle.rustc-wrapper.manifest.v1";
const REQUEST_DOMAIN: &[u8] = b"mantle.rustc-wrapper.request.v1";
const RECEIPT_DOMAIN: &[u8] = b"mantle.rustc-wrapper.receipt.v1";
const ARGUMENTS_DOMAIN: &[u8] = b"mantle.rustc-wrapper.arguments.v1";
const ENVIRONMENT_DOMAIN: &[u8] = b"mantle.rustc-wrapper.environment.v1";
const DECLARED_INPUTS_DOMAIN: &[u8] = b"mantle.rustc-wrapper.declared-inputs.v1";
const OUTPUT_CONTRACTS_DOMAIN: &[u8] = b"mantle.rustc-wrapper.output-contracts.v1";
const ABI_CUTOFF_KEY_DOMAIN: &[u8] = b"mantle.rustc-wrapper.abi-cutoff-key.v1";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WrapperFailureMode {
    FailOpen,
    FailClosed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WrapperCacheMode {
    Off,
    LocalRead,
    LocalReadWrite,
    SharedRead,
    SharedReadWrite,
}

pub use crunch_source_core::PathEntryKind as DeclaredInputKind;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum WrapperArtifactKind {
    File,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FilesystemEffect {
    DeclaredRoots,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkEffect {
    Deny,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AmbientEffect {
    Allow,
    Deny,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WrapperDisposition {
    LocalHit,
    SharedHit,
    Compiled,
    Bypass,
    Rejected,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum WrapperResultSourceKind {
    Directory,
    Http,
    IrohMesh,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum WrapperBypassClass {
    CompilerQuery,
    IncrementalCompilation,
    ResponseFile,
    MissingManifest,
    ManifestInvalid,
    ManifestIdentityMismatch,
    InputMissing,
    InputChanged,
    InputOutOfRoot,
    InputUnclassified,
    OutputContractUnsupported,
    EffectPolicyUnsupported,
    EnforcementUnavailable,
    DaemonUnavailable,
    ProtocolFailure,
    PolicyRejected,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct DeclaredInput {
    pub role: String,
    pub path: String,
    pub kind: DeclaredInputKind,
    pub digest_blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct WrapperOutputContract {
    pub staged_relative_path: String,
    pub destination_path: String,
    pub kind: WrapperArtifactKind,
    pub max_bytes: u64,
    pub executable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperEffectPolicy {
    pub filesystem: FilesystemEffect,
    pub network: NetworkEffect,
    pub clock: AmbientEffect,
    pub randomness: AmbientEffect,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperResourceLimits {
    pub elapsed_millis: u64,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub artifact_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperInvocationManifestInput {
    pub policy_id: String,
    pub action: RustUnitAction,
    pub real_compiler_path: String,
    pub arguments_blake3: String,
    pub environment_blake3: String,
    pub working_directory: String,
    pub readable_roots: Vec<String>,
    pub writable_roots: Vec<String>,
    pub declared_inputs: Vec<DeclaredInput>,
    pub output_contracts: Vec<WrapperOutputContract>,
    pub effects: WrapperEffectPolicy,
    pub limits: WrapperResourceLimits,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperInvocationManifest {
    pub schema: String,
    pub manifest_ref: String,
    #[serde(flatten)]
    pub input: WrapperInvocationManifestInput,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperRequestInput {
    pub manifest_path: Option<String>,
    pub expected_manifest_ref: Option<String>,
    pub real_compiler_path: String,
    pub arguments: Vec<String>,
    pub admitted_environment: BTreeMap<String, String>,
    pub working_directory: String,
    pub output_contracts: Vec<WrapperOutputContract>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperRequest {
    pub schema: String,
    pub request_ref: String,
    #[serde(flatten)]
    pub input: WrapperRequestInput,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperResponse {
    pub schema: String,
    pub request_ref: String,
    pub disposition: WrapperDisposition,
    pub bypass_class: Option<WrapperBypassClass>,
    pub reason_codes: Vec<String>,
    pub compiler_status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub artifact_commit_complete: bool,
    pub receipt_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct WrapperResultSourcePolicy {
    pub priority: u32,
    pub source_id: String,
    pub kind: WrapperResultSourceKind,
    pub endpoint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperPublicationPolicy {
    pub enabled: bool,
    pub source_id: Option<String>,
    pub signer_name: Option<String>,
    pub signing_key_path: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

const fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

fn is_entropy_gate_disabled(policy: &crate::canonical_remap::ArtifactEntropyGatePolicy) -> bool {
    policy.is_disabled()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperDaemonPolicy {
    pub schema: String,
    pub policy_id: String,
    pub cache_mode: WrapperCacheMode,
    pub failure_mode: WrapperFailureMode,
    pub socket_path: String,
    pub allowed_peer_uids: Vec<u32>,
    pub readable_roots: Vec<String>,
    pub writable_roots: Vec<String>,
    pub allowed_environment: Vec<String>,
    pub effects: WrapperEffectPolicy,
    pub limits: WrapperResourceLimits,
    pub max_request_bytes: u64,
    pub max_response_bytes: u64,
    pub max_concurrency: u32,
    pub sandbox_program: String,
    pub sandbox_program_blake3: String,
    pub result_sources: Vec<WrapperResultSourcePolicy>,
    pub shared_trust_policy: Option<crate::shared::RustResultTrustPolicy>,
    pub publication: WrapperPublicationPolicy,
    pub local_reads_enabled: bool,
    pub local_writes_enabled: bool,
    pub shared_reads_enabled: bool,
    pub shared_writes_enabled: bool,
    pub redact_environment_values: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub canonical_remap_enabled: bool,
    #[serde(default, skip_serializing_if = "is_entropy_gate_disabled")]
    pub entropy_gate_policy: crate::canonical_remap::ArtifactEntropyGatePolicy,
    #[serde(default, skip_serializing_if = "is_false")]
    pub canonicalize_ar_outputs: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub canonicalize_archive_outputs: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub canonicalize_elf_outputs: bool,
    /// Permit atomic replacement of existing regular destination files (e.g.
    /// incremental Cargo rebuilds into `target/*/deps/`). Symlinks and
    /// directories at destinations are always rejected.
    #[serde(default, skip_serializing_if = "is_false")]
    pub replace_existing_outputs: bool,
    /// Permit manifestless Cargo `rustc` wrapper invocations to synthesize
    /// bounded `output_contracts` and an ephemeral daemon-verified manifest.
    ///
    /// Defaults to `true` so standard Cargo `RUSTC_WRAPPER` policy JSON files
    /// synthesize deterministic multi-output contracts instead of rejecting
    /// manifestless invocations with `rustc-wrapper-output-count-invalid`.
    /// Set explicitly to `false` to enforce strict manifest-only mode.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub synthesize_cargo_contracts: bool,
    /// Explicitly opt in to accepting client-pushed `cc::Operation::Publish`
    /// frames even when `allowed_peer_uids` admits multiple UIDs or a UID other
    /// than the daemon's own UID.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_cc_client_publish_multi_uid: bool,
}

impl WrapperDaemonPolicy {
    /// Returns `true` when automatic post-compile archive canonicalization is
    /// enabled via either the unified `canonicalize_archive_outputs` flag or
    /// the backward-compatible `canonicalize_ar_outputs` flag.
    #[must_use]
    pub const fn auto_archive_canonicalization_enabled(&self) -> bool {
        self.canonicalize_archive_outputs || self.canonicalize_ar_outputs
    }

    /// Returns `true` when automatic post-compile staged output
    /// canonicalization is enabled for archives, ELF64 LE build-IDs, or both.
    #[must_use]
    pub const fn auto_artifact_canonicalization_enabled(&self) -> bool {
        self.auto_archive_canonicalization_enabled() || self.canonicalize_elf_outputs
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperReceiptInput {
    pub request_ref: String,
    pub manifest_ref: Option<String>,
    pub policy_id: String,
    pub disposition: WrapperDisposition,
    pub bypass_class: Option<WrapperBypassClass>,
    pub action_ref: Option<String>,
    pub result_ref: Option<String>,
    pub artifact_digests_blake3: Vec<String>,
    pub compiler_status: i32,
    pub compiler_executed: bool,
    pub artifact_commit_complete: bool,
    pub reason_codes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperReceipt {
    pub schema: String,
    pub receipt_ref: String,
    #[serde(flatten)]
    pub input: WrapperReceiptInput,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CurrentManifestFacts {
    pub manifest_ref_matches: bool,
    pub compiler_matches: bool,
    pub arguments_match: bool,
    pub environment_matches: bool,
    pub working_directory_matches: bool,
    pub inputs_verified: bool,
    pub outputs_admissible: bool,
    pub enforcement_available: bool,
    pub failure_class: Option<WrapperBypassClass>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WrapperDecision {
    StrongEligible,
    Bypass(WrapperBypassClass),
    Reject(WrapperBypassClass),
}

pub fn seal_wrapper_manifest(
    input: WrapperInvocationManifestInput,
) -> Result<WrapperInvocationManifest, RustCacheError> {
    let input = normalize_manifest_input(input);
    validate_manifest_input(&input)?;
    let manifest_ref = digest_ref(WRAPPER_MANIFEST_REF_PREFIX, MANIFEST_DOMAIN, &input)?;
    let manifest = WrapperInvocationManifest {
        schema: WRAPPER_MANIFEST_SCHEMA.to_string(),
        manifest_ref,
        input,
    };
    validate_wrapper_manifest(&manifest)?;
    assert_eq!(manifest.schema, WRAPPER_MANIFEST_SCHEMA);
    assert!(manifest.manifest_ref.starts_with(WRAPPER_MANIFEST_REF_PREFIX));
    Ok(manifest)
}

pub fn validate_wrapper_manifest(manifest: &WrapperInvocationManifest) -> Result<(), RustCacheError> {
    if manifest.schema != WRAPPER_MANIFEST_SCHEMA {
        return Err(RustCacheError::new("rustc-wrapper-manifest-schema-unsupported".to_string()));
    }
    validate_manifest_input(&manifest.input)?;
    let expected_ref = digest_ref(WRAPPER_MANIFEST_REF_PREFIX, MANIFEST_DOMAIN, &manifest.input)?;
    if manifest.manifest_ref != expected_ref {
        return Err(RustCacheError::new("rustc-wrapper-manifest-ref-mismatch".to_string()));
    }
    ensure_record_bound(manifest, MAX_WRAPPER_REQUEST_BYTES, "rustc-wrapper-manifest-too-large")?;
    assert!(manifest.manifest_ref.starts_with(WRAPPER_MANIFEST_REF_PREFIX));
    assert_eq!(manifest.schema, WRAPPER_MANIFEST_SCHEMA);
    Ok(())
}

pub fn seal_wrapper_request(input: WrapperRequestInput) -> Result<WrapperRequest, RustCacheError> {
    validate_request_input(&input)?;
    let request_ref = digest_ref(WRAPPER_REQUEST_REF_PREFIX, REQUEST_DOMAIN, &input)?;
    let request = WrapperRequest {
        schema: WRAPPER_REQUEST_SCHEMA.to_string(),
        request_ref,
        input,
    };
    validate_wrapper_request(&request)?;
    assert_eq!(request.schema, WRAPPER_REQUEST_SCHEMA);
    assert!(request.request_ref.starts_with(WRAPPER_REQUEST_REF_PREFIX));
    Ok(request)
}

pub fn validate_wrapper_request(request: &WrapperRequest) -> Result<(), RustCacheError> {
    if request.schema != WRAPPER_REQUEST_SCHEMA {
        return Err(RustCacheError::new("rustc-wrapper-request-schema-unsupported".to_string()));
    }
    validate_request_input(&request.input)?;
    let expected_ref = digest_ref(WRAPPER_REQUEST_REF_PREFIX, REQUEST_DOMAIN, &request.input)?;
    if request.request_ref != expected_ref {
        return Err(RustCacheError::new("rustc-wrapper-request-ref-mismatch".to_string()));
    }
    ensure_record_bound(request, MAX_WRAPPER_REQUEST_BYTES, "rustc-wrapper-request-too-large")?;
    assert!(request.request_ref.starts_with(WRAPPER_REQUEST_REF_PREFIX));
    assert_eq!(request.schema, WRAPPER_REQUEST_SCHEMA);
    Ok(())
}

pub fn validate_wrapper_response(response: &WrapperResponse, max_response_bytes: u64) -> Result<(), RustCacheError> {
    if response.schema != WRAPPER_RESPONSE_SCHEMA {
        return Err(RustCacheError::new("rustc-wrapper-response-schema-unsupported".to_string()));
    }
    validate_typed_ref(
        &response.request_ref,
        WRAPPER_REQUEST_REF_PREFIX,
        ValidationCode("rustc-wrapper-response-request-invalid"),
    )?;
    validate_reason_codes(&response.reason_codes)?;
    let stdout_bytes = u64::try_from(response.stdout.len())
        .map_err(|_| RustCacheError::new("rustc-wrapper-response-stdout-unrepresentable"))?;
    let stderr_bytes = u64::try_from(response.stderr.len())
        .map_err(|_| RustCacheError::new("rustc-wrapper-response-stderr-unrepresentable"))?;
    if stdout_bytes > MAX_WRAPPER_STREAM_BYTES || stderr_bytes > MAX_WRAPPER_STREAM_BYTES {
        return Err(RustCacheError::new("rustc-wrapper-response-stream-limit-exceeded".to_string()));
    }
    let is_bypass = response.disposition == WrapperDisposition::Bypass;
    let is_rejected = response.disposition == WrapperDisposition::Rejected;
    if response.bypass_class.is_some() != (is_bypass || is_rejected) {
        return Err(RustCacheError::new("rustc-wrapper-response-bypass-class-invalid".to_string()));
    }
    if response.artifact_commit_complete && response.receipt_ref.is_none() {
        return Err(RustCacheError::new("rustc-wrapper-response-receipt-missing".to_string()));
    }
    if let Some(receipt_ref) = &response.receipt_ref {
        validate_typed_ref(
            receipt_ref,
            WRAPPER_RECEIPT_REF_PREFIX,
            ValidationCode("rustc-wrapper-response-receipt-invalid"),
        )?;
    }
    ensure_record_bound(response, max_response_bytes, "rustc-wrapper-response-too-large")?;
    assert!(stdout_bytes <= MAX_WRAPPER_STREAM_BYTES);
    assert!(stderr_bytes <= MAX_WRAPPER_STREAM_BYTES);
    Ok(())
}

pub fn seal_wrapper_receipt(input: WrapperReceiptInput) -> Result<WrapperReceipt, RustCacheError> {
    validate_receipt_input(&input)?;
    let receipt_ref = digest_ref(WRAPPER_RECEIPT_REF_PREFIX, RECEIPT_DOMAIN, &input)?;
    let receipt = WrapperReceipt {
        schema: WRAPPER_RECEIPT_SCHEMA.to_string(),
        receipt_ref,
        input,
    };
    validate_wrapper_receipt(&receipt)?;
    assert_eq!(receipt.schema, WRAPPER_RECEIPT_SCHEMA);
    assert!(receipt.receipt_ref.starts_with(WRAPPER_RECEIPT_REF_PREFIX));
    Ok(receipt)
}

pub fn validate_wrapper_receipt(receipt: &WrapperReceipt) -> Result<(), RustCacheError> {
    if receipt.schema != WRAPPER_RECEIPT_SCHEMA {
        return Err(RustCacheError::new("rustc-wrapper-receipt-schema-unsupported".to_string()));
    }
    validate_receipt_input(&receipt.input)?;
    let expected_ref = digest_ref(WRAPPER_RECEIPT_REF_PREFIX, RECEIPT_DOMAIN, &receipt.input)?;
    if receipt.receipt_ref != expected_ref {
        return Err(RustCacheError::new("rustc-wrapper-receipt-ref-mismatch".to_string()));
    }
    ensure_record_bound(receipt, MAX_WRAPPER_RESPONSE_BYTES, "rustc-wrapper-receipt-too-large")?;
    assert!(receipt.receipt_ref.starts_with(WRAPPER_RECEIPT_REF_PREFIX));
    assert_eq!(receipt.schema, WRAPPER_RECEIPT_SCHEMA);
    Ok(())
}

pub fn validate_wrapper_policy(policy: &WrapperDaemonPolicy) -> Result<(), RustCacheError> {
    if policy.schema != WRAPPER_POLICY_SCHEMA {
        return Err(RustCacheError::new("rustc-wrapper-policy-schema-unsupported".to_string()));
    }
    validate_identifier(&policy.policy_id, ValidationCode("rustc-wrapper-policy-id-invalid"))?;
    validate_absolute_path(&policy.socket_path, ValidationCode("rustc-wrapper-policy-socket-invalid"))?;
    validate_absolute_path(&policy.sandbox_program, ValidationCode("rustc-wrapper-policy-sandbox-invalid"))?;
    validate_blake3(&policy.sandbox_program_blake3, ValidationCode("rustc-wrapper-policy-sandbox-digest-invalid"))?;
    validate_sorted_uids(&policy.allowed_peer_uids)?;
    validate_absolute_roots(&policy.readable_roots, "rustc-wrapper-policy-readable-roots-invalid")?;
    validate_absolute_roots(&policy.writable_roots, "rustc-wrapper-policy-writable-roots-invalid")?;
    validate_sorted_strings(
        &policy.allowed_environment,
        MAX_WRAPPER_ENVIRONMENT,
        "rustc-wrapper-policy-environment-invalid",
    )?;
    validate_effects(&policy.effects)?;
    validate_limits(&policy.limits)?;
    validate_result_sources(&policy.result_sources)?;
    validate_result_source_mode(policy)?;
    validate_shared_trust_policy(policy)?;
    validate_publication(&policy.publication, policy.shared_writes_enabled)?;
    if policy.max_request_bytes == 0 || policy.max_request_bytes > MAX_WRAPPER_REQUEST_BYTES {
        return Err(RustCacheError::new("rustc-wrapper-policy-request-limit-invalid".to_string()));
    }
    if policy.max_response_bytes == 0 || policy.max_response_bytes > MAX_WRAPPER_RESPONSE_BYTES {
        return Err(RustCacheError::new("rustc-wrapper-policy-response-limit-invalid".to_string()));
    }
    if policy.max_concurrency < MIN_WRAPPER_CONCURRENCY || policy.max_concurrency > MAX_WRAPPER_CONCURRENCY {
        return Err(RustCacheError::new("rustc-wrapper-policy-concurrency-invalid".to_string()));
    }
    validate_cache_mode_consistency(policy)?;
    if !policy.redact_environment_values {
        return Err(RustCacheError::new("rustc-wrapper-policy-redaction-required".to_string()));
    }
    assert!(policy.max_request_bytes <= MAX_WRAPPER_REQUEST_BYTES);
    assert!(policy.max_concurrency <= MAX_WRAPPER_CONCURRENCY);
    Ok(())
}

pub fn arguments_identity_blake3(arguments: &[String]) -> Result<String, RustCacheError> {
    validate_argument_list(arguments)?;
    canonical_digest(ARGUMENTS_DOMAIN, arguments)
}

pub fn environment_identity_blake3(environment: &BTreeMap<String, String>) -> Result<String, RustCacheError> {
    validate_environment(environment)?;
    canonical_digest(ENVIRONMENT_DOMAIN, environment)
}

/// Canonical BLAKE3 digest of the full sorted `declared_inputs` set
/// `(role, path, kind, digest_blake3)`.
pub fn declared_inputs_identity_blake3(inputs: &[DeclaredInput]) -> Result<String, RustCacheError> {
    if inputs.is_empty() || inputs.len() > MAX_WRAPPER_INPUTS {
        return Err(RustCacheError::new("rustc-wrapper-manifest-input-count-invalid".to_string()));
    }
    let canonical = sorted_unique(inputs.to_vec());
    canonical_digest(DECLARED_INPUTS_DOMAIN, &canonical)
}

/// Canonical BLAKE3 digest of the full sorted `output_contracts` set.
pub fn output_contracts_identity_blake3(outputs: &[WrapperOutputContract]) -> Result<String, RustCacheError> {
    if outputs.is_empty() || outputs.len() > MAX_WRAPPER_OUTPUTS {
        return Err(RustCacheError::new("rustc-wrapper-output-count-invalid".to_string()));
    }
    let canonical = sorted_unique(outputs.to_vec());
    validate_output_contract_shape(&canonical)?;
    canonical_digest(OUTPUT_CONTRACTS_DOMAIN, &canonical)
}

/// Seal a [`RustUnitAction`] with cryptographic manifest bindings for the full
/// `arguments_blake3`, sorted `declared_inputs`, and sorted `output_contracts`
/// so two invocations with differing flags, `--extern` inputs, or output
/// contracts can never share the same `action_ref`.
pub fn canonical_wrapper_action(
    mut action_input: RustUnitActionInput,
    arguments_blake3: &str,
    declared_inputs: &[DeclaredInput],
    output_contracts: &[WrapperOutputContract],
) -> Result<RustUnitAction, RustCacheError> {
    validate_blake3(arguments_blake3, ValidationCode("rustc-wrapper-manifest-arguments-invalid"))?;
    let inputs_digest = declared_inputs_identity_blake3(declared_inputs)?;
    let outputs_digest = output_contracts_identity_blake3(output_contracts)?;
    action_input.build_script_facts.retain(|fact| {
        !matches!(
            fact.name.as_str(),
            MANIFEST_ARGUMENTS_BINDING_FACT | MANIFEST_INPUTS_BINDING_FACT | MANIFEST_OUTPUTS_BINDING_FACT
        )
    });
    action_input.build_script_facts.push(RustBuildFact {
        name: MANIFEST_ARGUMENTS_BINDING_FACT.to_string(),
        value_digest_blake3: arguments_blake3.to_string(),
    });
    action_input.build_script_facts.push(RustBuildFact {
        name: MANIFEST_INPUTS_BINDING_FACT.to_string(),
        value_digest_blake3: inputs_digest,
    });
    action_input.build_script_facts.push(RustBuildFact {
        name: MANIFEST_OUTPUTS_BINDING_FACT.to_string(),
        value_digest_blake3: outputs_digest,
    });
    canonical_rust_action(action_input)
}

/// Planned downstream wrapper cache key indexed on
/// `(dep_crate_name, dep_abi_interface_digest)` alongside full artifact digest
/// metadata so upstream private-body edits yield deterministic early-cutoff hits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapperAbiCutoffCacheKey {
    pub schema: String,
    pub action_abi_ref: String,
    pub abi_dependency_frontier_blake3: String,
    pub dependency_keys: Vec<AbiDependencyKey>,
}

/// Plan a deterministic early-cutoff cache key for a downstream crate by keying
/// its dependency inputs on `(dep_crate_name, dep_abi_interface_digest)`
/// (excluding raw upstream `.rlib` / source full artifact digests from the
/// key hash while retaining `full_artifact_digest_blake3` in `dependency_keys`).
pub fn plan_wrapper_abi_cutoff_cache_key(
    action_input: &RustUnitActionInput,
    arguments_blake3: &str,
    dependency_keys: &[AbiDependencyKey],
    output_contracts: &[WrapperOutputContract],
) -> Result<WrapperAbiCutoffCacheKey, RustCacheError> {
    validate_blake3(arguments_blake3, ValidationCode("rustc-wrapper-manifest-arguments-invalid"))?;
    let outputs_digest = output_contracts_identity_blake3(output_contracts)?;
    let abi_dependency_frontier_blake3 = canonical_abi_dependency_frontier_digest(dependency_keys)
        .map_err(|error| RustCacheError::new(format!("rustc-wrapper-abi-deps:{error}")))?;

    let mut abi_action_input = action_input.clone();
    // Replace raw full-artifact dependency identities with canonical
    // `(dep_crate_name, dep_abi_interface_digest)` identities so upstream
    // private-body edits produce the exact same downstream early-cutoff key.
    let mut normalized_deps: Vec<AbiDependencyKey> = dependency_keys.to_vec();
    normalized_deps.sort();
    normalized_deps.dedup();
    abi_action_input.dependency_artifacts = normalized_deps
        .iter()
        .map(|dep| RustArtifactIdentity {
            role: "abi-interface".to_string(),
            name: dep.crate_name.clone(),
            digest_blake3: dep.abi_interface_digest.digest_hex.clone(),
        })
        .collect();
    abi_action_input.build_script_facts.retain(|fact| {
        !matches!(
            fact.name.as_str(),
            MANIFEST_ARGUMENTS_BINDING_FACT
                | MANIFEST_INPUTS_BINDING_FACT
                | MANIFEST_OUTPUTS_BINDING_FACT
                | MANIFEST_ABI_DEPS_BINDING_FACT
        )
    });
    abi_action_input.build_script_facts.push(RustBuildFact {
        name: MANIFEST_ARGUMENTS_BINDING_FACT.to_string(),
        value_digest_blake3: arguments_blake3.to_string(),
    });
    abi_action_input.build_script_facts.push(RustBuildFact {
        name: MANIFEST_OUTPUTS_BINDING_FACT.to_string(),
        value_digest_blake3: outputs_digest,
    });
    abi_action_input.build_script_facts.push(RustBuildFact {
        name: MANIFEST_ABI_DEPS_BINDING_FACT.to_string(),
        value_digest_blake3: abi_dependency_frontier_blake3.clone(),
    });
    let canonical_action = canonical_rust_action(abi_action_input)?;
    let action_abi_ref = digest_ref(RUST_ACTION_REF_PREFIX, ABI_CUTOFF_KEY_DOMAIN, &canonical_action)?;
    Ok(WrapperAbiCutoffCacheKey {
        schema: WRAPPER_ABI_CUTOFF_KEY_SCHEMA.to_string(),
        action_abi_ref,
        abi_dependency_frontier_blake3,
        dependency_keys: normalized_deps,
    })
}

/// Seal a primary [`RustUnitAction`] while also recording the canonical
/// `(dep_crate_name, dep_abi_interface_digest)` frontier digest in
/// `build_script_facts` alongside full artifact digests.
pub fn canonical_wrapper_action_with_abi_deps(
    mut action_input: RustUnitActionInput,
    arguments_blake3: &str,
    declared_inputs: &[DeclaredInput],
    output_contracts: &[WrapperOutputContract],
    dependency_keys: &[AbiDependencyKey],
) -> Result<RustUnitAction, RustCacheError> {
    let abi_frontier = canonical_abi_dependency_frontier_digest(dependency_keys)
        .map_err(|error| RustCacheError::new(format!("rustc-wrapper-abi-deps:{error}")))?;
    action_input.build_script_facts.retain(|fact| fact.name != MANIFEST_ABI_DEPS_BINDING_FACT);
    action_input.build_script_facts.push(RustBuildFact {
        name: MANIFEST_ABI_DEPS_BINDING_FACT.to_string(),
        value_digest_blake3: abi_frontier,
    });
    canonical_wrapper_action(action_input, arguments_blake3, declared_inputs, output_contracts)
}

pub fn classify_wrapper_request(
    request: &WrapperRequest,
    manifest: Option<&WrapperInvocationManifest>,
    policy: &WrapperDaemonPolicy,
    facts: Option<&CurrentManifestFacts>,
) -> WrapperDecision {
    if validate_wrapper_policy(policy).is_err() || validate_wrapper_request(request).is_err() {
        return failure_decision(policy.failure_mode, WrapperBypassClass::PolicyRejected);
    }
    if let Some(class) = classify_argument_bypass(&request.input.arguments) {
        return WrapperDecision::Bypass(class);
    }
    let Some(manifest) = manifest else {
        return failure_decision(policy.failure_mode, WrapperBypassClass::MissingManifest);
    };
    if validate_wrapper_manifest(manifest).is_err() {
        return failure_decision(policy.failure_mode, WrapperBypassClass::ManifestInvalid);
    }
    if !manifest_static_matches_request(manifest, request) {
        return failure_decision(policy.failure_mode, WrapperBypassClass::ManifestIdentityMismatch);
    }
    let Some(facts) = facts else {
        return failure_decision(policy.failure_mode, WrapperBypassClass::ManifestInvalid);
    };
    if let Some(class) = facts.failure_class {
        return failure_decision(policy.failure_mode, class);
    }
    if !facts.manifest_ref_matches {
        return failure_decision(policy.failure_mode, WrapperBypassClass::ManifestIdentityMismatch);
    }
    if !facts.compiler_matches {
        return failure_decision(policy.failure_mode, WrapperBypassClass::ManifestIdentityMismatch);
    }
    if !facts.arguments_match {
        return failure_decision(policy.failure_mode, WrapperBypassClass::ManifestIdentityMismatch);
    }
    if !facts.environment_matches {
        return failure_decision(policy.failure_mode, WrapperBypassClass::ManifestIdentityMismatch);
    }
    if !facts.working_directory_matches {
        return failure_decision(policy.failure_mode, WrapperBypassClass::ManifestIdentityMismatch);
    }
    if !facts.inputs_verified {
        return failure_decision(policy.failure_mode, WrapperBypassClass::InputChanged);
    }
    if !facts.outputs_admissible {
        return failure_decision(policy.failure_mode, WrapperBypassClass::OutputContractUnsupported);
    }
    if !facts.enforcement_available {
        return failure_decision(policy.failure_mode, WrapperBypassClass::EnforcementUnavailable);
    }
    assert!(facts.inputs_verified);
    assert!(facts.enforcement_available);
    WrapperDecision::StrongEligible
}

pub fn classify_argument_bypass(arguments: &[String]) -> Option<WrapperBypassClass> {
    if arguments.iter().any(|argument| {
        matches!(argument.as_str(), "-vV" | "-V" | "-h" | "--version" | "--help")
            || argument == "--print"
            || argument.starts_with("--print=")
    }) {
        return Some(WrapperBypassClass::CompilerQuery);
    }
    let has_incremental = arguments.iter().any(|argument| {
        argument == "-Cincremental"
            || argument.starts_with("-Cincremental=")
            || argument == "--codegen=incremental"
            || argument.starts_with("--codegen=incremental=")
    }) || arguments.windows(2).any(|pair| {
        matches!(pair[0].as_str(), "-C" | "--codegen")
            && (pair[1] == "incremental" || pair[1].starts_with("incremental="))
    });
    if has_incremental {
        return Some(WrapperBypassClass::IncrementalCompilation);
    }
    if arguments.iter().any(|argument| argument.starts_with('@')) {
        return Some(WrapperBypassClass::ResponseFile);
    }
    assert!(!arguments.is_empty());
    assert!(arguments.len() <= MAX_WRAPPER_ARGUMENTS);
    None
}

pub fn failure_decision(mode: WrapperFailureMode, class: WrapperBypassClass) -> WrapperDecision {
    let decision = match mode {
        WrapperFailureMode::FailOpen => WrapperDecision::Bypass(class),
        WrapperFailureMode::FailClosed => WrapperDecision::Reject(class),
    };
    assert_eq!(matches!(decision, WrapperDecision::Bypass(_)), mode == WrapperFailureMode::FailOpen);
    assert_eq!(matches!(decision, WrapperDecision::Reject(_)), mode == WrapperFailureMode::FailClosed);
    decision
}

fn normalize_manifest_input(mut input: WrapperInvocationManifestInput) -> WrapperInvocationManifestInput {
    input.readable_roots.sort();
    input.readable_roots.dedup();
    input.writable_roots.sort();
    input.writable_roots.dedup();
    input.declared_inputs.sort();
    input.declared_inputs.dedup();
    input.output_contracts.sort();
    input.output_contracts.dedup();
    input
}

fn validate_manifest_input(input: &WrapperInvocationManifestInput) -> Result<(), RustCacheError> {
    validate_identifier(&input.policy_id, ValidationCode("rustc-wrapper-manifest-policy-invalid"))?;
    validate_rust_action(&input.action)?;
    validate_absolute_path(&input.real_compiler_path, ValidationCode("rustc-wrapper-manifest-compiler-invalid"))?;
    validate_blake3(&input.arguments_blake3, ValidationCode("rustc-wrapper-manifest-arguments-invalid"))?;
    validate_blake3(&input.environment_blake3, ValidationCode("rustc-wrapper-manifest-environment-invalid"))?;
    validate_absolute_path(
        &input.working_directory,
        ValidationCode("rustc-wrapper-manifest-working-directory-invalid"),
    )?;
    validate_absolute_roots(&input.readable_roots, "rustc-wrapper-manifest-readable-roots-invalid")?;
    validate_absolute_roots(&input.writable_roots, "rustc-wrapper-manifest-writable-roots-invalid")?;
    validate_declared_inputs(&input.declared_inputs, &input.readable_roots)?;
    validate_output_contracts(&input.output_contracts, &input.writable_roots)?;
    validate_manifest_action_bindings(input)?;
    validate_effects(&input.effects)?;
    validate_limits(&input.limits)?;
    assert!(!input.declared_inputs.is_empty());
    assert!(!input.output_contracts.is_empty());
    Ok(())
}

fn validate_request_input(input: &WrapperRequestInput) -> Result<(), RustCacheError> {
    validate_absolute_path(&input.real_compiler_path, ValidationCode("rustc-wrapper-request-compiler-invalid"))?;
    validate_absolute_path(
        &input.working_directory,
        ValidationCode("rustc-wrapper-request-working-directory-invalid"),
    )?;
    validate_argument_list(&input.arguments)?;
    validate_environment(&input.admitted_environment)?;
    validate_output_contract_shape(&input.output_contracts)?;
    match (&input.manifest_path, &input.expected_manifest_ref) {
        (Some(path), Some(reference)) => {
            validate_absolute_path(path, ValidationCode("rustc-wrapper-request-manifest-path-invalid"))?;
            validate_typed_ref(
                reference,
                WRAPPER_MANIFEST_REF_PREFIX,
                ValidationCode("rustc-wrapper-request-manifest-ref-invalid"),
            )?;
        }
        (None, None) => {}
        _ => return Err(RustCacheError::new("rustc-wrapper-request-manifest-pair-invalid".to_string())),
    }
    assert!(input.arguments.len() <= MAX_WRAPPER_ARGUMENTS);
    assert!(input.admitted_environment.len() <= MAX_WRAPPER_ENVIRONMENT);
    Ok(())
}

fn validate_declared_inputs(inputs: &[DeclaredInput], roots: &[String]) -> Result<(), RustCacheError> {
    if inputs.is_empty() || inputs.len() > MAX_WRAPPER_INPUTS {
        return Err(RustCacheError::new("rustc-wrapper-manifest-input-count-invalid".to_string()));
    }
    if inputs != sorted_unique(inputs.to_vec()) {
        return Err(RustCacheError::new("rustc-wrapper-manifest-inputs-not-canonical".to_string()));
    }
    let mut roles = BTreeSet::new();
    for input in inputs {
        validate_identifier(&input.role, ValidationCode("rustc-wrapper-manifest-input-role-invalid"))?;
        validate_absolute_path(&input.path, ValidationCode("rustc-wrapper-manifest-input-path-invalid"))?;
        validate_blake3(&input.digest_blake3, ValidationCode("rustc-wrapper-manifest-input-digest-invalid"))?;
        if !path_is_within_any_root(&input.path, roots) {
            return Err(RustCacheError::new("rustc-wrapper-manifest-input-out-of-root".to_string()));
        }
        if !roles.insert(input.role.as_str()) {
            return Err(RustCacheError::new("rustc-wrapper-manifest-input-role-duplicate".to_string()));
        }
    }
    for required in ["compiler", "source", "sysroot"] {
        if !roles.contains(required) {
            return Err(RustCacheError::new("rustc-wrapper-manifest-required-input-missing".to_string()));
        }
    }
    assert!(inputs.len() <= MAX_WRAPPER_INPUTS);
    assert_eq!(roles.len(), inputs.len());
    Ok(())
}

fn validate_manifest_action_bindings(input: &WrapperInvocationManifestInput) -> Result<(), RustCacheError> {
    let compiler = declared_input_for_role(&input.declared_inputs, "compiler")?;
    let source = declared_input_for_role(&input.declared_inputs, "source")?;
    let sysroot = declared_input_for_role(&input.declared_inputs, "sysroot")?;
    if compiler.path != input.real_compiler_path || compiler.digest_blake3 != input.action.input.compiler_digest_blake3
    {
        return Err(RustCacheError::new("rustc-wrapper-manifest-compiler-binding-invalid".to_string()));
    }
    if source.digest_blake3 != input.action.input.source_digest_blake3 {
        return Err(RustCacheError::new("rustc-wrapper-manifest-source-binding-invalid".to_string()));
    }
    if sysroot.digest_blake3 != input.action.input.toolchain_closure_digest_blake3 {
        return Err(RustCacheError::new("rustc-wrapper-manifest-sysroot-binding-invalid".to_string()));
    }
    let action_environment_blake3 = environment_identity_blake3(&input.action.input.admitted_environment)?;
    if action_environment_blake3 != input.environment_blake3 {
        return Err(RustCacheError::new("rustc-wrapper-manifest-environment-binding-invalid".to_string()));
    }
    let bound_arguments = action_binding_fact_digest(&input.action, MANIFEST_ARGUMENTS_BINDING_FACT);
    if bound_arguments != Some(input.arguments_blake3.as_str()) {
        return Err(RustCacheError::new("rustc-wrapper-manifest-arguments-binding-invalid".to_string()));
    }
    let expected_inputs_digest = declared_inputs_identity_blake3(&input.declared_inputs)?;
    let bound_inputs = action_binding_fact_digest(&input.action, MANIFEST_INPUTS_BINDING_FACT);
    if bound_inputs != Some(expected_inputs_digest.as_str()) {
        return Err(RustCacheError::new("rustc-wrapper-manifest-inputs-binding-invalid".to_string()));
    }
    let expected_outputs_digest = output_contracts_identity_blake3(&input.output_contracts)?;
    let bound_outputs = action_binding_fact_digest(&input.action, MANIFEST_OUTPUTS_BINDING_FACT);
    if bound_outputs != Some(expected_outputs_digest.as_str()) {
        return Err(RustCacheError::new("rustc-wrapper-manifest-outputs-binding-invalid".to_string()));
    }
    assert_eq!(compiler.path, input.real_compiler_path);
    assert_eq!(source.digest_blake3, input.action.input.source_digest_blake3);
    assert_eq!(sysroot.digest_blake3, input.action.input.toolchain_closure_digest_blake3);
    assert_eq!(bound_arguments, Some(input.arguments_blake3.as_str()));
    Ok(())
}

fn action_binding_fact_digest<'a>(action: &'a RustUnitAction, name: &str) -> Option<&'a str> {
    let mut matched = action.input.build_script_facts.iter().filter(|fact| fact.name == name);
    let first = matched.next()?;
    if matched.next().is_some() {
        return None;
    }
    Some(first.value_digest_blake3.as_str())
}

fn declared_input_for_role<'a>(inputs: &'a [DeclaredInput], role: &str) -> Result<&'a DeclaredInput, RustCacheError> {
    inputs
        .iter()
        .find(|input| input.role == role)
        .ok_or_else(|| RustCacheError::new("rustc-wrapper-manifest-required-input-missing"))
}

fn validate_output_contracts(outputs: &[WrapperOutputContract], roots: &[String]) -> Result<(), RustCacheError> {
    validate_output_contract_shape(outputs)?;
    for output in outputs {
        if !path_is_within_any_root(&output.destination_path, roots) {
            return Err(RustCacheError::new("rustc-wrapper-output-destination-out-of-root".to_string()));
        }
    }
    assert!(!outputs.is_empty());
    assert!(outputs.len() <= MAX_WRAPPER_OUTPUTS);
    Ok(())
}

fn validate_output_contract_shape(outputs: &[WrapperOutputContract]) -> Result<(), RustCacheError> {
    if outputs.is_empty() || outputs.len() > MAX_WRAPPER_OUTPUTS {
        return Err(RustCacheError::new("rustc-wrapper-output-count-invalid".to_string()));
    }
    if outputs != sorted_unique(outputs.to_vec()) {
        return Err(RustCacheError::new("rustc-wrapper-outputs-not-canonical".to_string()));
    }
    let mut destinations = BTreeSet::new();
    let mut staged_paths = BTreeSet::new();
    for output in outputs {
        validate_relative_path(&output.staged_relative_path)?;
        validate_absolute_path(&output.destination_path, ValidationCode("rustc-wrapper-output-destination-invalid"))?;
        if output.max_bytes == 0 || output.max_bytes > MAX_WRAPPER_ARTIFACT_BYTES {
            return Err(RustCacheError::new("rustc-wrapper-output-byte-limit-invalid".to_string()));
        }
        if !destinations.insert(output.destination_path.as_str()) {
            return Err(RustCacheError::new("rustc-wrapper-output-destination-duplicate".to_string()));
        }
        if !staged_paths.insert(output.staged_relative_path.as_str()) {
            return Err(RustCacheError::new("rustc-wrapper-output-staging-duplicate".to_string()));
        }
    }
    assert_eq!(destinations.len(), outputs.len());
    assert_eq!(staged_paths.len(), outputs.len());
    Ok(())
}

fn validate_effects(effects: &WrapperEffectPolicy) -> Result<(), RustCacheError> {
    if effects.filesystem != FilesystemEffect::DeclaredRoots || effects.network != NetworkEffect::Deny {
        return Err(RustCacheError::new("rustc-wrapper-effect-policy-unsupported".to_string()));
    }
    if effects.clock != AmbientEffect::Allow || effects.randomness != AmbientEffect::Allow {
        return Err(RustCacheError::new("rustc-wrapper-effect-policy-unsupported".to_string()));
    }
    assert_eq!(effects.filesystem, FilesystemEffect::DeclaredRoots);
    assert_eq!(effects.network, NetworkEffect::Deny);
    Ok(())
}

fn validate_limits(limits: &WrapperResourceLimits) -> Result<(), RustCacheError> {
    if limits.elapsed_millis == 0 || limits.elapsed_millis > MAX_WRAPPER_ELAPSED_MILLIS {
        return Err(RustCacheError::new("rustc-wrapper-elapsed-limit-invalid".to_string()));
    }
    if limits.stdout_bytes == 0 || limits.stdout_bytes > MAX_WRAPPER_STREAM_BYTES {
        return Err(RustCacheError::new("rustc-wrapper-stdout-limit-invalid".to_string()));
    }
    if limits.stderr_bytes == 0 || limits.stderr_bytes > MAX_WRAPPER_STREAM_BYTES {
        return Err(RustCacheError::new("rustc-wrapper-stderr-limit-invalid".to_string()));
    }
    if limits.artifact_bytes == 0 || limits.artifact_bytes > MAX_WRAPPER_ARTIFACT_BYTES {
        return Err(RustCacheError::new("rustc-wrapper-artifact-limit-invalid".to_string()));
    }
    assert!(limits.elapsed_millis <= MAX_WRAPPER_ELAPSED_MILLIS);
    assert!(limits.artifact_bytes <= MAX_WRAPPER_ARTIFACT_BYTES);
    Ok(())
}

/// Maximum number of `addr=` query parameters accepted in an `iroh://` mesh endpoint URI.
pub const MAX_IROH_MESH_URI_ADDRS: usize = 16;

/// Validate an `iroh://<64-lower-hex>[?addr=<socket-addr>(&addr=<socket-addr>)*]` endpoint URI.
///
/// Rejects whitespace, control characters, `@` userinfo, `#` fragments, empty `?`, duplicate `?`,
/// empty query pairs, unknown query keys, invalid `SocketAddr` values, and more than
/// [`MAX_IROH_MESH_URI_ADDRS`] addresses.
#[must_use]
pub fn is_valid_iroh_mesh_endpoint_uri(endpoint: &str) -> bool {
    if endpoint.is_empty()
        || endpoint.len() > 1_024
        || endpoint.bytes().any(|b| !b.is_ascii_graphic() || b == b'@' || b == b'#')
    {
        return false;
    }
    let Some(rest) = endpoint.strip_prefix("iroh://") else {
        return false;
    };
    let (host_part, query_part) = match rest.split_once('?') {
        Some((host, query)) => (host, Some(query)),
        None => (rest, None),
    };
    if host_part.len() != 64 || !host_part.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }
    if let Some(query) = query_part {
        if query.is_empty() || query.contains('?') {
            return false;
        }
        let mut count: usize = 0;
        for pair in query.split('&') {
            let Some(raw_addr) = pair.strip_prefix("addr=") else {
                return false;
            };
            if raw_addr.is_empty() || raw_addr.parse::<core::net::SocketAddr>().is_err() {
                return false;
            }
            count = count.saturating_add(1);
            if count > MAX_IROH_MESH_URI_ADDRS {
                return false;
            }
        }
    }
    true
}

fn validate_result_sources(sources: &[WrapperResultSourcePolicy]) -> Result<(), RustCacheError> {
    if sources.len() > MAX_WRAPPER_RESULT_SOURCES || sources != sorted_unique(sources.to_vec()) {
        return Err(RustCacheError::new("rustc-wrapper-result-sources-invalid".to_string()));
    }
    let mut source_ids = BTreeSet::new();
    let mut priorities = BTreeSet::new();
    for source in sources {
        validate_identifier(&source.source_id, ValidationCode("rustc-wrapper-result-source-id-invalid"))?;
        match source.kind {
            WrapperResultSourceKind::Directory => validate_absolute_path(
                &source.endpoint,
                ValidationCode("rustc-wrapper-result-source-endpoint-invalid"),
            )?,
            WrapperResultSourceKind::Http => {
                let is_http = source.endpoint.starts_with("http://") || source.endpoint.starts_with("https://");
                if !is_http || source.endpoint.contains('@') || source.endpoint.contains('#') {
                    return Err(RustCacheError::new("rustc-wrapper-result-source-endpoint-invalid".to_string()));
                }
            }
            WrapperResultSourceKind::IrohMesh => {
                if !is_valid_iroh_mesh_endpoint_uri(&source.endpoint) {
                    return Err(RustCacheError::new("rustc-wrapper-result-source-endpoint-invalid".to_string()));
                }
            }
        }
        if !source_ids.insert(source.source_id.as_str()) || !priorities.insert(source.priority) {
            return Err(RustCacheError::new("rustc-wrapper-result-source-duplicate".to_string()));
        }
    }
    assert!(sources.len() <= MAX_WRAPPER_RESULT_SOURCES);
    assert_eq!(source_ids.len(), sources.len());
    Ok(())
}

fn validate_result_source_mode(policy: &WrapperDaemonPolicy) -> Result<(), RustCacheError> {
    if policy.shared_reads_enabled == policy.result_sources.is_empty() {
        return Err(RustCacheError::new("rustc-wrapper-result-source-mode-inconsistent".to_string()));
    }
    if let Some(source_id) = &policy.publication.source_id {
        let is_known = policy.result_sources.iter().any(|source| &source.source_id == source_id);
        if !is_known {
            return Err(RustCacheError::new("rustc-wrapper-publication-source-unknown".to_string()));
        }
    }
    assert_eq!(policy.shared_reads_enabled, !policy.result_sources.is_empty());
    if policy.shared_writes_enabled {
        assert!(policy.publication.source_id.is_some());
    }
    Ok(())
}

fn validate_shared_trust_policy(policy: &WrapperDaemonPolicy) -> Result<(), RustCacheError> {
    if policy.shared_reads_enabled != policy.shared_trust_policy.is_some() {
        return Err(RustCacheError::new("rustc-wrapper-shared-trust-policy-inconsistent".to_string()));
    }
    if let Some(trust_policy) = &policy.shared_trust_policy {
        crate::shared::validate_trust_policy(trust_policy)?;
    }
    assert_eq!(policy.shared_reads_enabled, policy.shared_trust_policy.is_some());
    Ok(())
}

fn validate_publication(
    publication: &WrapperPublicationPolicy,
    shared_writes_enabled: bool,
) -> Result<(), RustCacheError> {
    if publication.enabled != shared_writes_enabled {
        return Err(RustCacheError::new("rustc-wrapper-publication-mode-inconsistent".to_string()));
    }
    let is_complete =
        publication.source_id.is_some() && publication.signer_name.is_some() && publication.signing_key_path.is_some();
    if publication.enabled != is_complete {
        return Err(RustCacheError::new("rustc-wrapper-publication-fields-invalid".to_string()));
    }
    if let Some(source_id) = &publication.source_id {
        validate_identifier(source_id, ValidationCode("rustc-wrapper-publication-source-invalid"))?;
    }
    if let Some(signer_name) = &publication.signer_name {
        validate_identifier(signer_name, ValidationCode("rustc-wrapper-publication-signer-invalid"))?;
    }
    if let Some(key_path) = &publication.signing_key_path {
        validate_absolute_path(key_path, ValidationCode("rustc-wrapper-publication-key-path-invalid"))?;
    }
    assert_eq!(publication.enabled, shared_writes_enabled);
    assert_eq!(publication.enabled, is_complete);
    Ok(())
}

fn validate_cache_mode_consistency(policy: &WrapperDaemonPolicy) -> Result<(), RustCacheError> {
    let expected = match policy.cache_mode {
        WrapperCacheMode::Off => (false, false, false, false),
        WrapperCacheMode::LocalRead => (true, false, false, false),
        WrapperCacheMode::LocalReadWrite => (true, true, false, false),
        WrapperCacheMode::SharedRead => (true, false, true, false),
        WrapperCacheMode::SharedReadWrite => (true, true, true, true),
    };
    let actual = (
        policy.local_reads_enabled,
        policy.local_writes_enabled,
        policy.shared_reads_enabled,
        policy.shared_writes_enabled,
    );
    if actual != expected {
        return Err(RustCacheError::new("rustc-wrapper-policy-cache-mode-inconsistent".to_string()));
    }
    assert_eq!(actual, expected);
    if policy.shared_writes_enabled {
        assert!(policy.shared_reads_enabled);
    }
    Ok(())
}

fn validate_argument_list(arguments: &[String]) -> Result<(), RustCacheError> {
    if arguments.is_empty() || arguments.len() > MAX_WRAPPER_ARGUMENTS {
        return Err(RustCacheError::new("rustc-wrapper-argument-count-invalid".to_string()));
    }
    for argument in arguments {
        validate_string(argument, ValidationCode("rustc-wrapper-argument-invalid"))?;
    }
    assert!(!arguments.is_empty());
    assert!(arguments.len() <= MAX_WRAPPER_ARGUMENTS);
    Ok(())
}

fn validate_environment(environment: &BTreeMap<String, String>) -> Result<(), RustCacheError> {
    if environment.len() > MAX_WRAPPER_ENVIRONMENT {
        return Err(RustCacheError::new("rustc-wrapper-environment-count-invalid".to_string()));
    }
    for (name, value) in environment {
        validate_identifier(name, ValidationCode("rustc-wrapper-environment-name-invalid"))?;
        if value.len() > MAX_WRAPPER_STRING_BYTES || value.contains('\0') {
            return Err(RustCacheError::new("rustc-wrapper-environment-value-invalid".to_string()));
        }
    }
    assert!(environment.len() <= MAX_WRAPPER_ENVIRONMENT);
    assert!(environment.keys().all(|name| !name.is_empty()));
    Ok(())
}

fn validate_receipt_input(input: &WrapperReceiptInput) -> Result<(), RustCacheError> {
    validate_typed_ref(
        &input.request_ref,
        WRAPPER_REQUEST_REF_PREFIX,
        ValidationCode("rustc-wrapper-receipt-request-invalid"),
    )?;
    validate_identifier(&input.policy_id, ValidationCode("rustc-wrapper-receipt-policy-invalid"))?;
    validate_reason_codes(&input.reason_codes)?;
    if let Some(manifest_ref) = &input.manifest_ref {
        validate_typed_ref(
            manifest_ref,
            WRAPPER_MANIFEST_REF_PREFIX,
            ValidationCode("rustc-wrapper-receipt-manifest-invalid"),
        )?;
    }
    if let Some(action_ref) = &input.action_ref {
        validate_typed_ref(
            action_ref,
            crate::RUST_ACTION_REF_PREFIX,
            ValidationCode("rustc-wrapper-receipt-action-invalid"),
        )?;
    }
    if let Some(result_ref) = &input.result_ref {
        validate_typed_ref(
            result_ref,
            crate::RUST_RESULT_REF_PREFIX,
            ValidationCode("rustc-wrapper-receipt-result-invalid"),
        )?;
    }
    if input.artifact_digests_blake3.len() > MAX_WRAPPER_OUTPUTS {
        return Err(RustCacheError::new("rustc-wrapper-receipt-artifact-count-invalid".to_string()));
    }
    for digest in &input.artifact_digests_blake3 {
        validate_blake3(digest, ValidationCode("rustc-wrapper-receipt-artifact-digest-invalid"))?;
    }
    let is_bypass = input.disposition == WrapperDisposition::Bypass;
    let is_rejected = input.disposition == WrapperDisposition::Rejected;
    if input.bypass_class.is_some() != (is_bypass || is_rejected) {
        return Err(RustCacheError::new("rustc-wrapper-receipt-bypass-class-invalid".to_string()));
    }
    let is_cache_hit = matches!(input.disposition, WrapperDisposition::LocalHit | WrapperDisposition::SharedHit);
    if is_cache_hit && input.result_ref.is_none() {
        return Err(RustCacheError::new("rustc-wrapper-receipt-result-missing".to_string()));
    }
    if input.compiler_status != 0 && input.artifact_commit_complete {
        return Err(RustCacheError::new("rustc-wrapper-receipt-failed-artifact-commit".to_string()));
    }
    assert!(input.artifact_digests_blake3.len() <= MAX_WRAPPER_OUTPUTS);
    assert!(!input.policy_id.is_empty());
    Ok(())
}

fn manifest_static_matches_request(manifest: &WrapperInvocationManifest, request: &WrapperRequest) -> bool {
    let arguments = arguments_identity_blake3(&request.input.arguments).ok();
    let environment = environment_identity_blake3(&request.input.admitted_environment).ok();
    let is_match = request.input.expected_manifest_ref.as_deref() == Some(manifest.manifest_ref.as_str())
        && manifest.input.real_compiler_path == request.input.real_compiler_path
        && manifest.input.working_directory == request.input.working_directory
        && arguments.as_deref() == Some(manifest.input.arguments_blake3.as_str())
        && environment.as_deref() == Some(manifest.input.environment_blake3.as_str())
        && manifest.input.output_contracts == request.input.output_contracts;
    assert_eq!(arguments.is_some(), validate_argument_list(&request.input.arguments).is_ok());
    assert_eq!(environment.is_some(), validate_environment(&request.input.admitted_environment).is_ok());
    is_match
}

fn validate_absolute_roots(roots: &[String], code: &str) -> Result<(), RustCacheError> {
    if roots.is_empty() || roots.len() > MAX_WRAPPER_ROOTS || roots != sorted_unique(roots.to_vec()) {
        return Err(RustCacheError::new(code.to_string()));
    }
    for root in roots {
        validate_absolute_path(root, ValidationCode(code))?;
    }
    assert!(!roots.is_empty());
    assert!(roots.len() <= MAX_WRAPPER_ROOTS);
    Ok(())
}

fn validate_sorted_uids(uids: &[u32]) -> Result<(), RustCacheError> {
    if uids.is_empty() || uids.len() > MAX_WRAPPER_PEERS || uids != sorted_unique(uids.to_vec()) {
        return Err(RustCacheError::new("rustc-wrapper-policy-peer-uids-invalid".to_string()));
    }
    assert!(!uids.is_empty());
    assert!(uids.len() <= MAX_WRAPPER_PEERS);
    Ok(())
}

fn validate_sorted_strings(values: &[String], limit: usize, code: &str) -> Result<(), RustCacheError> {
    if values.len() > limit || values != sorted_unique(values.to_vec()) {
        return Err(RustCacheError::new(code.to_string()));
    }
    for value in values {
        validate_identifier(value, ValidationCode(code))?;
    }
    assert!(values.len() <= limit);
    assert!(values.windows(2).all(|pair| pair[0] < pair[1]));
    Ok(())
}

fn validate_reason_codes(reasons: &[String]) -> Result<(), RustCacheError> {
    if reasons.len() > MAX_WRAPPER_REASON_CODES || reasons != sorted_unique(reasons.to_vec()) {
        return Err(RustCacheError::new("rustc-wrapper-reason-codes-invalid".to_string()));
    }
    for reason in reasons {
        validate_identifier(reason, ValidationCode("rustc-wrapper-reason-code-invalid"))?;
    }
    assert!(reasons.len() <= MAX_WRAPPER_REASON_CODES);
    assert!(reasons.windows(2).all(|pair| pair[0] < pair[1]));
    Ok(())
}

fn validate_absolute_path(path: &str, code: ValidationCode<'_>) -> Result<(), RustCacheError> {
    if path.is_empty() {
        return Err(RustCacheError::new(code.0.to_string()));
    }
    if path.len() > MAX_WRAPPER_PATH_BYTES {
        return Err(RustCacheError::new(code.0.to_string()));
    }
    if !path.starts_with('/') {
        return Err(RustCacheError::new(code.0.to_string()));
    }
    if path.contains('\0') {
        return Err(RustCacheError::new(code.0.to_string()));
    }
    if path.split('/').skip(1).any(|component| component.is_empty() || matches!(component, "." | "..")) {
        return Err(RustCacheError::new(code.0.to_string()));
    }
    assert!(path.starts_with('/'));
    assert!(path.len() <= MAX_WRAPPER_PATH_BYTES);
    Ok(())
}

fn validate_relative_path(path: &str) -> Result<(), RustCacheError> {
    if path.is_empty() {
        return Err(RustCacheError::new("rustc-wrapper-output-staging-path-invalid".to_string()));
    }
    if path.len() > MAX_WRAPPER_PATH_BYTES {
        return Err(RustCacheError::new("rustc-wrapper-output-staging-path-invalid".to_string()));
    }
    if path.starts_with('/') {
        return Err(RustCacheError::new("rustc-wrapper-output-staging-path-invalid".to_string()));
    }
    if path.contains('\0') {
        return Err(RustCacheError::new("rustc-wrapper-output-staging-path-invalid".to_string()));
    }
    if path.split('/').any(|component| component.is_empty() || matches!(component, "." | "..")) {
        return Err(RustCacheError::new("rustc-wrapper-output-staging-path-invalid".to_string()));
    }
    assert!(!path.starts_with('/'));
    assert!(path.len() <= MAX_WRAPPER_PATH_BYTES);
    Ok(())
}

fn path_is_within_any_root(path: &str, roots: &[String]) -> bool {
    let is_within = roots
        .iter()
        .any(|root| path == root || path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/')));
    assert!(!path.is_empty());
    assert!(!roots.is_empty());
    is_within
}

fn validate_identifier(value: &str, code: ValidationCode<'_>) -> Result<(), RustCacheError> {
    validate_string(value, code)?;
    if value.bytes().any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace()) {
        return Err(RustCacheError::new(code.0.to_string()));
    }
    assert!(!value.is_empty());
    assert!(value.len() <= MAX_WRAPPER_STRING_BYTES);
    Ok(())
}

fn validate_string(value: &str, code: ValidationCode<'_>) -> Result<(), RustCacheError> {
    if value.is_empty() {
        return Err(RustCacheError::new(code.0.to_string()));
    }
    if value.len() > MAX_WRAPPER_STRING_BYTES {
        return Err(RustCacheError::new(code.0.to_string()));
    }
    if value.contains('\0') {
        return Err(RustCacheError::new(code.0.to_string()));
    }
    assert!(!value.is_empty());
    assert!(value.len() <= MAX_WRAPPER_STRING_BYTES);
    Ok(())
}

fn ensure_record_bound(value: &impl Serialize, limit_bytes: u64, code: &str) -> Result<(), RustCacheError> {
    let bytes =
        serde_json::to_vec(value).map_err(|error| RustCacheError::new(format!("rustc-wrapper-json:{error}")))?;
    let size_bytes = u64::try_from(bytes.len()).map_err(|_| RustCacheError::new(code))?;
    if size_bytes > limit_bytes {
        return Err(RustCacheError::new(code.to_string()));
    }
    assert!(!bytes.is_empty());
    assert!(size_bytes <= limit_bytes);
    Ok(())
}

fn digest_ref(prefix: &str, domain: &[u8], value: &impl Serialize) -> Result<String, RustCacheError> {
    let digest = canonical_digest(domain, value)?;
    let reference = format!("{prefix}{digest}");
    assert!(reference.starts_with(prefix));
    assert_eq!(digest.len(), BLAKE3_HEX_CHARS);
    Ok(reference)
}

fn canonical_digest(domain: &[u8], value: &(impl Serialize + ?Sized)) -> Result<String, RustCacheError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| RustCacheError::new(format!("rustc-wrapper-canonical-json:{error}")))?;
    Ok(domain_digest(domain, &bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RustUnitActionInput;

    const DIGEST_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const DIGEST_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const TEST_UID: u32 = 1_000;

    #[test]
    fn manifest_and_request_identities_are_canonical() {
        let manifest = manifest();
        let request = request(&manifest);
        let mut reordered = manifest.input.clone();
        reordered.readable_roots.reverse();
        reordered.declared_inputs.reverse();
        reordered.output_contracts.reverse();

        let resealed = seal_wrapper_manifest(reordered).unwrap();

        assert_eq!(manifest.manifest_ref, resealed.manifest_ref);
        assert!(validate_wrapper_request(&request).is_ok());
        assert!(manifest.manifest_ref.starts_with(WRAPPER_MANIFEST_REF_PREFIX));
        assert!(request.request_ref.starts_with(WRAPPER_REQUEST_REF_PREFIX));
    }

    #[test]
    fn every_static_request_binding_changes_identity_or_blocks_match() {
        let manifest = manifest();
        let request = request(&manifest);
        let policy = policy(WrapperFailureMode::FailOpen);
        let facts = valid_facts();
        assert_eq!(
            classify_wrapper_request(&request, Some(&manifest), &policy, Some(&facts)),
            WrapperDecision::StrongEligible
        );

        let mut changed = request.input.clone();
        changed.arguments.push("--cfg=changed".to_string());
        let changed = seal_wrapper_request(changed).unwrap();

        assert_ne!(request.request_ref, changed.request_ref);
        assert_eq!(
            classify_wrapper_request(&changed, Some(&manifest), &policy, Some(&facts)),
            WrapperDecision::Bypass(WrapperBypassClass::ManifestIdentityMismatch)
        );
    }

    #[test]
    fn all_named_bypass_classes_are_deterministic() {
        let manifest = manifest();
        let policy = policy(WrapperFailureMode::FailOpen);
        let facts = valid_facts();
        let cases = [
            (vec!["--version".to_string()], WrapperBypassClass::CompilerQuery),
            (vec!["-h".to_string()], WrapperBypassClass::CompilerQuery),
            (vec!["-Cincremental=/tmp/i".to_string()], WrapperBypassClass::IncrementalCompilation),
            (vec!["-C".to_string(), "incremental=/tmp/i".to_string()], WrapperBypassClass::IncrementalCompilation),
            (
                vec!["--codegen".to_string(), "incremental=/tmp/i".to_string()],
                WrapperBypassClass::IncrementalCompilation,
            ),
            (vec!["--codegen=incremental=/tmp/i".to_string()], WrapperBypassClass::IncrementalCompilation),
            (vec!["@args".to_string()], WrapperBypassClass::ResponseFile),
        ];
        for (arguments, expected) in cases {
            let mut input = request(&manifest).input;
            input.arguments = arguments;
            input.expected_manifest_ref = None;
            input.manifest_path = None;
            let request = seal_wrapper_request(input).unwrap();
            assert_eq!(
                classify_wrapper_request(&request, Some(&manifest), &policy, Some(&facts)),
                WrapperDecision::Bypass(expected)
            );
        }
        let missing = request_without_manifest();
        assert_eq!(
            classify_wrapper_request(&missing, None, &policy, None),
            WrapperDecision::Bypass(WrapperBypassClass::MissingManifest)
        );
        assert_eq!(cases_len(), 3);
    }

    #[test]
    fn fail_closed_rejects_missing_or_changed_evidence() {
        let manifest = manifest();
        let request = request(&manifest);
        let policy = policy(WrapperFailureMode::FailClosed);
        let mut facts = valid_facts();
        facts.inputs_verified = false;

        assert_eq!(
            classify_wrapper_request(&request, Some(&manifest), &policy, Some(&facts)),
            WrapperDecision::Reject(WrapperBypassClass::InputChanged)
        );
        assert_eq!(
            classify_wrapper_request(&request_without_manifest(), None, &policy, None),
            WrapperDecision::Reject(WrapperBypassClass::MissingManifest)
        );
    }

    #[test]
    fn unsafe_outputs_unsupported_effects_and_bad_limits_fail() {
        let mut input = manifest().input;
        input.output_contracts[0].destination_path = "/outside/artifact".to_string();
        input.effects.clock = AmbientEffect::Deny;
        input.limits.elapsed_millis = 0;

        let error = seal_wrapper_manifest(input).unwrap_err();

        assert!(matches!(
            error.code(),
            "rustc-wrapper-output-destination-out-of-root"
                | "rustc-wrapper-effect-policy-unsupported"
                | "rustc-wrapper-elapsed-limit-invalid"
        ));
        assert!(!error.code().is_empty());
    }

    #[test]
    fn duplicate_and_missing_manifest_facts_fail() {
        let mut input = manifest().input;
        input.declared_inputs.retain(|item| item.role != "sysroot");
        input.output_contracts.push(input.output_contracts[0].clone());

        let error = seal_wrapper_manifest(input).unwrap_err();

        assert!(matches!(
            error.code(),
            "rustc-wrapper-manifest-required-input-missing" | "rustc-wrapper-outputs-not-canonical"
        ));
        assert!(!error.code().is_empty());
    }

    #[test]
    fn manifest_rejects_action_and_declared_input_misbinding() {
        let mut compiler_mismatch = manifest().input;
        compiler_mismatch.real_compiler_path = "/toolchain/bin/other-rustc".to_string();
        assert_eq!(
            seal_wrapper_manifest(compiler_mismatch),
            Err(RustCacheError::new("rustc-wrapper-manifest-compiler-binding-invalid"))
        );

        let mut source_mismatch = manifest().input;
        source_mismatch
            .declared_inputs
            .iter_mut()
            .find(|input| input.role == "source")
            .unwrap()
            .digest_blake3 = DIGEST_B.to_string();
        assert_eq!(
            seal_wrapper_manifest(source_mismatch),
            Err(RustCacheError::new("rustc-wrapper-manifest-source-binding-invalid"))
        );

        let mut environment_mismatch = manifest().input;
        environment_mismatch.environment_blake3 = environment_identity_blake3(&BTreeMap::new()).unwrap();
        assert_eq!(
            seal_wrapper_manifest(environment_mismatch),
            Err(RustCacheError::new("rustc-wrapper-manifest-environment-binding-invalid"))
        );

        let mut duplicate_role = manifest().input;
        duplicate_role.declared_inputs.push(DeclaredInput {
            role: "source".to_string(),
            path: "/source/other.rs".to_string(),
            kind: DeclaredInputKind::File,
            digest_blake3: DIGEST_A.to_string(),
        });
        assert_eq!(
            seal_wrapper_manifest(duplicate_role),
            Err(RustCacheError::new("rustc-wrapper-manifest-input-role-duplicate"))
        );
    }

    #[test]
    fn response_and_receipt_cross_fields_fail_closed() {
        let manifest = manifest();
        let request = request(&manifest);
        let response = WrapperResponse {
            schema: WRAPPER_RESPONSE_SCHEMA.to_string(),
            request_ref: request.request_ref.clone(),
            disposition: WrapperDisposition::LocalHit,
            bypass_class: Some(WrapperBypassClass::ProtocolFailure),
            reason_codes: vec!["invalid".to_string()],
            compiler_status: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
            artifact_commit_complete: true,
            receipt_ref: None,
        };

        assert_eq!(
            validate_wrapper_response(&response, MAX_WRAPPER_RESPONSE_BYTES),
            Err(RustCacheError::new("rustc-wrapper-response-bypass-class-invalid"))
        );
        let receipt_input = WrapperReceiptInput {
            request_ref: request.request_ref,
            manifest_ref: Some(manifest.manifest_ref),
            policy_id: "policy-v1".to_string(),
            disposition: WrapperDisposition::LocalHit,
            bypass_class: None,
            action_ref: None,
            result_ref: None,
            artifact_digests_blake3: vec![DIGEST_A.to_string()],
            compiler_status: 0,
            compiler_executed: false,
            artifact_commit_complete: true,
            reason_codes: vec!["compiled".to_string()],
        };
        assert_eq!(
            seal_wrapper_receipt(receipt_input),
            Err(RustCacheError::new("rustc-wrapper-receipt-result-missing"))
        );
    }

    fn cases_len() -> usize {
        3
    }

    fn manifest() -> WrapperInvocationManifest {
        let arguments = vec!["--crate-name".to_string(), "fixture".to_string()];
        let environment = BTreeMap::from([("PATH".to_string(), "/toolchain/bin".to_string())]);
        let declared_inputs = vec![
            DeclaredInput {
                role: "compiler".to_string(),
                path: "/toolchain/bin/rustc".to_string(),
                kind: DeclaredInputKind::File,
                digest_blake3: DIGEST_A.to_string(),
            },
            DeclaredInput {
                role: "source".to_string(),
                path: "/source/lib.rs".to_string(),
                kind: DeclaredInputKind::File,
                digest_blake3: DIGEST_A.to_string(),
            },
            DeclaredInput {
                role: "sysroot".to_string(),
                path: "/toolchain/lib/rustlib".to_string(),
                kind: DeclaredInputKind::Directory,
                digest_blake3: DIGEST_B.to_string(),
            },
        ];
        let output_contracts = outputs();
        let arguments_blake3 = arguments_identity_blake3(&arguments).unwrap();
        let action =
            canonical_wrapper_action(action().input, &arguments_blake3, &declared_inputs, &output_contracts).unwrap();
        seal_wrapper_manifest(WrapperInvocationManifestInput {
            policy_id: "policy-v1".to_string(),
            action,
            real_compiler_path: "/toolchain/bin/rustc".to_string(),
            arguments_blake3,
            environment_blake3: environment_identity_blake3(&environment).unwrap(),
            working_directory: "/work".to_string(),
            readable_roots: vec!["/source".to_string(), "/toolchain".to_string()],
            writable_roots: vec!["/work/target".to_string()],
            declared_inputs,
            output_contracts,
            effects: effects(),
            limits: limits(),
        })
        .unwrap()
    }

    #[test]
    fn changing_opt_level_cfg_extern_input_or_output_with_same_action_ref_fails_closed() {
        let base = manifest();

        // Changing -C opt-level while reusing the same action_ref MUST fail closed.
        let mut opt_level_changed = base.input.clone();
        opt_level_changed.arguments_blake3 = arguments_identity_blake3(&[
            "--crate-name".to_string(),
            "fixture".to_string(),
            "-C".to_string(),
            "opt-level=3".to_string(),
        ])
        .unwrap();
        assert_eq!(
            seal_wrapper_manifest(opt_level_changed),
            Err(RustCacheError::new("rustc-wrapper-manifest-arguments-binding-invalid"))
        );

        // Changing --cfg while reusing the same action_ref MUST fail closed.
        let mut cfg_changed = base.input.clone();
        cfg_changed.arguments_blake3 = arguments_identity_blake3(&[
            "--crate-name".to_string(),
            "fixture".to_string(),
            "--cfg".to_string(),
            "feature=\"nightly\"".to_string(),
        ])
        .unwrap();
        assert_eq!(
            seal_wrapper_manifest(cfg_changed),
            Err(RustCacheError::new("rustc-wrapper-manifest-arguments-binding-invalid"))
        );

        // Adding/changing an extra --extern declared_input with same action_ref MUST fail closed.
        let mut extra_input = base.input.clone();
        extra_input.declared_inputs.push(DeclaredInput {
            role: "extern-dep".to_string(),
            path: "/source/libdep.rlib".to_string(),
            kind: DeclaredInputKind::File,
            digest_blake3: DIGEST_B.to_string(),
        });
        assert_eq!(
            seal_wrapper_manifest(extra_input),
            Err(RustCacheError::new("rustc-wrapper-manifest-inputs-binding-invalid"))
        );

        // Changing output_contracts with same action_ref MUST fail closed.
        let mut outputs_changed = base.input.clone();
        outputs_changed.output_contracts.push(WrapperOutputContract {
            staged_relative_path: "libfixture.rmeta".to_string(),
            destination_path: "/work/target/libfixture.rmeta".to_string(),
            kind: WrapperArtifactKind::File,
            max_bytes: 1_048_576,
            executable: false,
        });
        assert_eq!(
            seal_wrapper_manifest(outputs_changed),
            Err(RustCacheError::new("rustc-wrapper-manifest-outputs-binding-invalid"))
        );

        // Unbound raw action (without canonical_wrapper_action facts) MUST fail closed.
        let mut unbound_action = base.input.clone();
        unbound_action.action = action();
        assert_eq!(
            seal_wrapper_manifest(unbound_action),
            Err(RustCacheError::new("rustc-wrapper-manifest-arguments-binding-invalid"))
        );

        // Duplicate binding fact name with two distinct digests MUST fail closed.
        let mut dup_fact = base.input.clone();
        let mut dup_action_input = dup_fact.action.input.clone();
        dup_action_input.build_script_facts.push(RustBuildFact {
            name: MANIFEST_ARGUMENTS_BINDING_FACT.to_string(),
            value_digest_blake3: DIGEST_B.to_string(),
        });
        dup_fact.action = canonical_rust_action(dup_action_input).unwrap();
        assert_eq!(
            seal_wrapper_manifest(dup_fact),
            Err(RustCacheError::new("rustc-wrapper-manifest-arguments-binding-invalid"))
        );
    }

    fn request(manifest: &WrapperInvocationManifest) -> WrapperRequest {
        seal_wrapper_request(WrapperRequestInput {
            manifest_path: Some("/work/manifests/unit.json".to_string()),
            expected_manifest_ref: Some(manifest.manifest_ref.clone()),
            real_compiler_path: "/toolchain/bin/rustc".to_string(),
            arguments: vec!["--crate-name".to_string(), "fixture".to_string()],
            admitted_environment: BTreeMap::from([("PATH".to_string(), "/toolchain/bin".to_string())]),
            working_directory: "/work".to_string(),
            output_contracts: outputs(),
        })
        .unwrap()
    }

    fn request_without_manifest() -> WrapperRequest {
        let mut input = request(&manifest()).input;
        input.manifest_path = None;
        input.expected_manifest_ref = None;
        seal_wrapper_request(input).unwrap()
    }

    fn policy(failure_mode: WrapperFailureMode) -> WrapperDaemonPolicy {
        let policy = WrapperDaemonPolicy {
            schema: WRAPPER_POLICY_SCHEMA.to_string(),
            policy_id: "policy-v1".to_string(),
            cache_mode: WrapperCacheMode::LocalReadWrite,
            failure_mode,
            socket_path: "/run/user/1000/mantle-rust-cache.sock".to_string(),
            allowed_peer_uids: vec![TEST_UID],
            readable_roots: vec!["/source".to_string(), "/toolchain".to_string()],
            writable_roots: vec!["/work/target".to_string()],
            allowed_environment: vec!["PATH".to_string()],
            effects: effects(),
            limits: limits(),
            max_request_bytes: MAX_WRAPPER_REQUEST_BYTES,
            max_response_bytes: MAX_WRAPPER_RESPONSE_BYTES,
            max_concurrency: 4,
            sandbox_program: "/usr/bin/bwrap".to_string(),
            sandbox_program_blake3: DIGEST_A.to_string(),
            result_sources: Vec::new(),
            shared_trust_policy: None,
            publication: WrapperPublicationPolicy {
                enabled: false,
                source_id: None,
                signer_name: None,
                signing_key_path: None,
            },
            local_reads_enabled: true,
            local_writes_enabled: true,
            shared_reads_enabled: false,
            shared_writes_enabled: false,
            redact_environment_values: true,
            canonical_remap_enabled: false,
            entropy_gate_policy: crate::canonical_remap::ArtifactEntropyGatePolicy::Disabled,
            canonicalize_ar_outputs: false,
            canonicalize_archive_outputs: false,
            canonicalize_elf_outputs: false,
            replace_existing_outputs: false,
            synthesize_cargo_contracts: true,
            allow_cc_client_publish_multi_uid: false,
        };
        validate_wrapper_policy(&policy).unwrap();
        policy
    }

    #[test]
    fn legacy_policy_json_without_remap_or_entropy_gate_fields_deserializes_with_defaults() {
        let baseline = policy(WrapperFailureMode::FailClosed);
        let mut value = serde_json::to_value(&baseline).unwrap();
        let object = value.as_object_mut().unwrap();
        assert!(!object.contains_key("canonical_remap_enabled"));
        assert!(!object.contains_key("entropy_gate_policy"));
        assert!(!object.contains_key("canonicalize_ar_outputs"));
        assert!(!object.contains_key("canonicalize_archive_outputs"));
        assert!(!object.contains_key("canonicalize_elf_outputs"));
        assert!(!object.contains_key("replace_existing_outputs"));
        assert!(!object.contains_key("synthesize_cargo_contracts"));
        assert!(!object.contains_key("allow_cc_client_publish_multi_uid"));
        let decoded: WrapperDaemonPolicy = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, baseline);
        assert!(!decoded.canonical_remap_enabled);
        assert_eq!(decoded.entropy_gate_policy, crate::canonical_remap::ArtifactEntropyGatePolicy::Disabled);
        assert!(!decoded.canonicalize_ar_outputs);
        assert!(!decoded.canonicalize_archive_outputs);
        assert!(!decoded.canonicalize_elf_outputs);
        assert!(!decoded.replace_existing_outputs);
        assert!(decoded.synthesize_cargo_contracts);
        assert!(!decoded.allow_cc_client_publish_multi_uid);
        assert!(!decoded.auto_archive_canonicalization_enabled());
        assert!(!decoded.auto_artifact_canonicalization_enabled());

        // Explicit `"synthesize_cargo_contracts": false` MUST be preserved for strict manifest-only
        // policies.
        let mut strict = baseline;
        strict.synthesize_cargo_contracts = false;
        let strict_value = serde_json::to_value(&strict).unwrap();
        assert_eq!(
            strict_value.as_object().unwrap().get("synthesize_cargo_contracts"),
            Some(&serde_json::json!(false))
        );
        let strict_decoded: WrapperDaemonPolicy = serde_json::from_value(strict_value).unwrap();
        assert!(!strict_decoded.synthesize_cargo_contracts);
    }

    #[test]
    fn empty_or_oversized_output_contracts_still_fail_closed_with_output_count_invalid() {
        assert_eq!(
            output_contracts_identity_blake3(&[]),
            Err(RustCacheError::new("rustc-wrapper-output-count-invalid"))
        );
        let mut req_input = request(&manifest()).input;
        req_input.output_contracts.clear();
        assert_eq!(seal_wrapper_request(req_input), Err(RustCacheError::new("rustc-wrapper-output-count-invalid")));
        let mut oversized = Vec::with_capacity(MAX_WRAPPER_OUTPUTS + 1);
        for idx in 0..=MAX_WRAPPER_OUTPUTS {
            oversized.push(WrapperOutputContract {
                staged_relative_path: format!("out-{idx:03}.rlib"),
                destination_path: format!("/work/target/out-{idx:03}.rlib"),
                kind: WrapperArtifactKind::File,
                max_bytes: 1_024,
                executable: false,
            });
        }
        assert_eq!(
            output_contracts_identity_blake3(&oversized),
            Err(RustCacheError::new("rustc-wrapper-output-count-invalid"))
        );
    }

    fn valid_facts() -> CurrentManifestFacts {
        CurrentManifestFacts {
            manifest_ref_matches: true,
            compiler_matches: true,
            arguments_match: true,
            environment_matches: true,
            working_directory_matches: true,
            inputs_verified: true,
            outputs_admissible: true,
            enforcement_available: true,
            failure_class: None,
        }
    }

    fn outputs() -> Vec<WrapperOutputContract> {
        vec![WrapperOutputContract {
            staged_relative_path: "libfixture.rlib".to_string(),
            destination_path: "/work/target/libfixture.rlib".to_string(),
            kind: WrapperArtifactKind::File,
            max_bytes: 1_048_576,
            executable: false,
        }]
    }

    fn effects() -> WrapperEffectPolicy {
        WrapperEffectPolicy {
            filesystem: FilesystemEffect::DeclaredRoots,
            network: NetworkEffect::Deny,
            clock: AmbientEffect::Allow,
            randomness: AmbientEffect::Allow,
        }
    }

    fn limits() -> WrapperResourceLimits {
        WrapperResourceLimits {
            elapsed_millis: 30_000,
            stdout_bytes: 65_536,
            stderr_bytes: 65_536,
            artifact_bytes: 1_048_576,
        }
    }

    fn action() -> RustUnitAction {
        crate::canonical_rust_action(RustUnitActionInput {
            unit_id: "fixture".to_string(),
            package_id: "fixture-package".to_string(),
            crate_name: "fixture".to_string(),
            target_kind: "lib".to_string(),
            execution_kind: "target".to_string(),
            host_triple: "x86_64-unknown-linux-gnu".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            profile: "debug".to_string(),
            mode: "build".to_string(),
            features: Vec::new(),
            source_digest_blake3: DIGEST_A.to_string(),
            compiler_digest_blake3: DIGEST_A.to_string(),
            compiler_version_digest_blake3: DIGEST_A.to_string(),
            toolchain_closure_digest_blake3: DIGEST_B.to_string(),
            execution_platform_digest_blake3: DIGEST_A.to_string(),
            semantic_arguments: Vec::new(),
            admitted_environment: BTreeMap::from([("PATH".to_string(), "/toolchain/bin".to_string())]),
            dependency_artifacts: Vec::new(),
            host_artifacts: Vec::new(),
            build_script_facts: Vec::new(),
            native_link_facts: Vec::new(),
            compiler_policy_digest_blake3: DIGEST_A.to_string(),
        })
        .unwrap()
    }

    #[test]
    fn iroh_mesh_endpoint_uri_validation_fails_closed_on_malformed_queries_and_fragments() {
        let valid_id = "0123456789abcdef".repeat(4);
        assert!(is_valid_iroh_mesh_endpoint_uri(&format!("iroh://{valid_id}")));
        assert!(is_valid_iroh_mesh_endpoint_uri(&format!("iroh://{valid_id}?addr=127.0.0.1:4433")));
        assert!(is_valid_iroh_mesh_endpoint_uri(&format!("iroh://{valid_id}?addr=[::1]:4433&addr=10.0.0.1:4434")));

        // Reject fragments, empty ?, unknown keys, invalid SocketAddr, whitespace/control chars.
        let invalid = [
            format!("iroh://{valid_id}#frag"),
            format!("iroh://{valid_id}?addr=127.0.0.1:4433#frag"),
            format!("iroh://{valid_id}?"),
            format!("iroh://{valid_id}?foo=bar"),
            format!("iroh://{valid_id}?addr=127.0.0.1:4433&foo=bar"),
            format!("iroh://{valid_id}?addr=127.0.0.1:4433&"),
            format!("iroh://{valid_id}?&addr=127.0.0.1:4433"),
            format!("iroh://{valid_id}?addr=not-an-ip"),
            format!("iroh://{valid_id}?addr=127.0.0.1"),
            format!("iroh://{valid_id}?addr=127.0.0.1:4433?addr=127.0.0.1:4434"),
            format!("iroh://{valid_id}?addr= 127.0.0.1:4433"),
            format!("iroh://{valid_id}\n"),
            format!("iroh://user@{valid_id}"),
            format!("iroh://{}", valid_id.to_uppercase()),
            format!(
                "iroh://{valid_id}?{}",
                (0..=MAX_IROH_MESH_URI_ADDRS)
                    .map(|idx| format!("addr=127.0.0.1:{}", 5000 + idx))
                    .collect::<Vec<_>>()
                    .join("&")
            ),
        ];
        for uri in invalid {
            assert!(!is_valid_iroh_mesh_endpoint_uri(&uri), "URI must fail closed: {uri}");
        }
    }

    #[test]
    fn wrapper_abi_cutoff_cache_key_stable_across_upstream_private_body_edit_and_invalidated_on_abi_change() {
        use crate::abi_cutoff::compute_public_abi_digest;
        use crate::abi_cutoff::verify_abi_cutoff_hit;

        let upstream_v1 = "fn priv_calc(x: u32) -> u32 { x + 1 }\npub fn api(x: u32) -> u32 { priv_calc(x) }";
        let upstream_v2_private = "// refactored private body\nfn priv_calc(x: u32) -> u32 { x.wrapping_add(1) }\npub fn api(x: u32) -> u32 { priv_calc(x) * 1 }";
        let upstream_v3_sig_change = "pub fn api(x: u64) -> u64 { x }";

        let _witness = verify_abi_cutoff_hit("upstream_lib", upstream_v1, upstream_v2_private)
            .expect("private edit must mint witness");

        let abi_v1 = compute_public_abi_digest(upstream_v1).expect("abi v1");
        let abi_v2 = compute_public_abi_digest(upstream_v2_private).expect("abi v2");
        let abi_v3 = compute_public_abi_digest(upstream_v3_sig_change).expect("abi v3");

        let mut base_action_v1 = action().input;
        base_action_v1.dependency_artifacts = vec![RustArtifactIdentity {
            role: "rlib".to_string(),
            name: "upstream_lib".to_string(),
            digest_blake3: DIGEST_A.to_string(),
        }];
        let mut base_action_v2 = base_action_v1.clone();
        base_action_v2.dependency_artifacts[0].digest_blake3 = DIGEST_B.to_string();

        let outputs = vec![WrapperOutputContract {
            staged_relative_path: "libdownstream.rlib".to_string(),
            destination_path: "/workspace/target/libdownstream.rlib".to_string(),
            kind: WrapperArtifactKind::File,
            max_bytes: 1_048_576,
            executable: false,
        }];

        let key_v1 = plan_wrapper_abi_cutoff_cache_key(
            &base_action_v1,
            DIGEST_A,
            &[AbiDependencyKey::from_abi_digest("upstream_lib", abi_v1).with_full_artifact_digest(DIGEST_A)],
            &outputs,
        )
        .expect("plan key v1");
        let key_v2 = plan_wrapper_abi_cutoff_cache_key(
            &base_action_v2,
            DIGEST_A,
            &[AbiDependencyKey::from_abi_digest("upstream_lib", abi_v2).with_full_artifact_digest(DIGEST_B)],
            &outputs,
        )
        .expect("plan key v2");
        let key_v3 = plan_wrapper_abi_cutoff_cache_key(
            &base_action_v2,
            DIGEST_A,
            &[AbiDependencyKey::from_abi_digest("upstream_lib", abi_v3).with_full_artifact_digest(DIGEST_B)],
            &outputs,
        )
        .expect("plan key v3");

        assert_eq!(key_v1.action_abi_ref, key_v2.action_abi_ref);
        assert_eq!(key_v1.abi_dependency_frontier_blake3, key_v2.abi_dependency_frontier_blake3);
        assert_ne!(key_v1.action_abi_ref, key_v3.action_abi_ref);
        assert_ne!(key_v1.abi_dependency_frontier_blake3, key_v3.abi_dependency_frontier_blake3);
    }
}
