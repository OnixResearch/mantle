use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use clap::Subcommand;
use crunch_build::ExecutionProfile;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::errors::RunError;
use crate::foreign_derivation_import::AtermDerivationInput;
use crate::foreign_derivation_import::AtermProducerConfig;
use crate::foreign_derivation_import::CacheHint;
use crate::foreign_derivation_import::ForeignDerivationGraph;
use crate::foreign_derivation_import::ImportDiagnostic;
use crate::foreign_derivation_import::ImportReceipt;
use crate::foreign_derivation_import::MAX_ATERM_BUNDLE_BYTES;
use crate::foreign_derivation_import::MAX_ATERM_BUNDLE_DERIVATIONS;
use crate::foreign_derivation_import::MAX_ATERM_DERIVATION_BYTES;
use crate::foreign_derivation_import::MAX_SOURCE_PAYLOADS;
use crate::foreign_derivation_import::NixDerivationJsonExport;
use crate::foreign_derivation_import::NixProducerConfig;
use crate::foreign_derivation_import::PackageIndex;
use crate::foreign_derivation_import::TranslationPolicy;
use crate::foreign_derivation_import::admit_translated_graph;
use crate::foreign_derivation_import::foreign_import_non_claims;
use crate::foreign_derivation_import::lower_nix_derivation_json_closure;
use crate::foreign_derivation_import::lower_prefix_aware_aterm_closure;
use crate::foreign_derivation_import::normalize_nix_derivation_json_export;
use crate::foreign_derivation_import::parse_prefix_aware_aterm_bundle;
use crate::foreign_derivation_import::select_nix_derivation_json_closure;
use crate::foreign_derivation_import::translate_foreign_graph;
use crate::foreign_executable_plan::ForeignExecutablePlan;
use crate::foreign_executable_plan::compile_foreign_executable_plan_with_profile_and_route;
use crate::foreign_provenance_audit::ForeignProvenanceAuditReceipt;
use crate::foreign_provenance_audit::ForeignProvenanceAuditRequest;
use crate::foreign_provenance_audit::audit_foreign_realization;
use crate::foreign_realization::ForeignCacheClosurePolicy;
use crate::foreign_realization::ForeignRealizationAdmission;
use crate::foreign_realization::ForeignSourceAdmission;
use crate::foreign_realization::is_cache_only_foreign_plan;
use crate::foreign_realization::validate_cache_only_source_bundle;
use crate::foreign_realization::validate_foreign_cache_closure_policy;
use crate::foreign_realization::validate_foreign_realization_admission;
use crate::foreign_realization::validate_foreign_source_admission;
use crate::foreign_realization_shell::ForeignRealizationRequest;
use crate::foreign_realization_shell::realize_foreign_plan;
use crate::nix_producer::NIX_PRODUCER_CONTRACT_SCHEMA;
use crate::nix_producer::NixProducerRequest as BackendContractRequest;
use crate::nix_producer::ProducerBackendKind;
use crate::nix_producer::ProducerBudget;
use crate::nix_producer::ProducerTarget;
use crate::nix_producer_shell::BackendRunConfig;
use crate::nix_producer_shell::run_backend;
use crate::source_bundle::ForeignSourcePathBinding;
use crate::source_bundle::SourceBundleManifest;
use crate::source_bundle::plan_bound_foreign_source_bundle;
use crate::source_bundle::plan_empty_source_bundle;
use crate::source_bundle::write_json_atomically;

/// Fixed reads a `prepare-sources` run performs around its per-binding source reads: the plan
/// JSON plus the bounded Nario archive inputs.
const PREPARE_SOURCES_FIXED_READ_CALLS: u32 = 1 + NARIO_SOURCE_ARCHIVE_COUNT_MAX as u32;
/// `prepare-sources` reads at most one source binding per graph source payload, so the admitted
/// read budget covers a maximum-size producer source set plus the fixed reads.
const MAX_FOREIGN_READ_CALLS: u32 = MAX_SOURCE_PAYLOADS as u32 + PREPARE_SOURCES_FIXED_READ_CALLS;
const _: () = assert!(MAX_FOREIGN_READ_CALLS >= MAX_SOURCE_PAYLOADS as u32);
const CLI_REPORT_SCHEMA: &str = "mantle-foreign-import-cli-v1";
const VALIDATE_COMMAND: &str = "validate";
const PLAN_COMMAND: &str = "plan";
const REALIZE_COMMAND: &str = "realize";
const AUDIT_COMMAND: &str = "audit";
const PREPARE_SOURCES_COMMAND: &str = "prepare-sources";
const PRODUCE_NIX_COMMAND: &str = "produce-nix";
/// The one planned write of every producer: both artifacts published into the selected output
/// directory.
const PRODUCER_ARTIFACTS_EFFECT: &str = "foreign-producer-artifacts";
/// Route-v2 realize writes one exclusive lock file per selected root derivation.
const REALIZATION_LOCKS_EFFECT: &str = "foreign-realization-locks";
/// Route-v2 realize publishes the receipt write-once into this built-root index.
const REALIZATION_BUILT_ROOT_INDEX_EFFECT: &str = "foreign-realization-built-root-index";
const MAX_BACKEND_EVAL_ARGS: usize = 64;
const PRODUCE_ATERM_COMMAND: &str = "produce-aterm";
const PRODUCE_BACKEND_COMMAND: &str = "produce-backend";
const ACCEPTED_VERDICT: &str = "accepted";
const REJECTED_VERDICT: &str = "rejected";
const FAILURE_EXIT_CODE: u8 = 1;
const FOREIGN_BUILD_CORES_MIN: u32 = 1;
const FOREIGN_BUILD_CORES_MAX: u32 = 64;
pub(crate) const DEFAULT_FOREIGN_BUILD_CORES: u32 = FOREIGN_BUILD_CORES_MIN;
const JSON_SERIALIZATION_CONTEXT: &str = "serializing foreign import CLI report";
const JSON_ARTIFACT_SERIALIZATION_CONTEXT: &str = "serializing foreign import producer artifact";
const DEFAULT_PACKAGE_NAME: &str = "hello";
const DEFAULT_SYSTEM: &str = "x86_64-linux";
const DEFAULT_PRODUCER_REVISION: &str = "unknown";
const DEFAULT_CACHE_TRUST_SCOPE: &str = "trusted-binary-cache";
const NIXPKGS_GRAPH_FILE: &str = "nixpkgs.graph.json";
const NIXPKGS_INDEX_FILE: &str = "nixpkgs.index.json";
const ATERM_GRAPH_FILE: &str = "foreign-aterm.graph.json";
const ATERM_INDEX_FILE: &str = "foreign-aterm.index.json";
const DRV_SPEC_SEPARATOR: char = '=';
const SOURCE_BINDING_SEPARATOR: char = '=';
const DRV_FILE_EXTENSION: &str = "drv";
const NIX_LOGICAL_STORE_PREFIX: &str = "/nix/store";
const NIX_LOGICAL_STORE_PREFIX_ROOT: &str = "/";
const NARIO_SOURCE_ARCHIVE_COUNT_MAX: usize = 16;
const NARIO_SOURCE_PREPARATION_SCHEMA: &str = "mantle-nario-v2-source-preparation-v1";
pub(crate) const DEFAULT_FOREIGN_JSON_ARTIFACT_BYTES_MAX: u64 = 268_435_456;

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ForeignImportAction {
    /// Validate lowered foreign derivation graph, package-index, policy, and optional receipt JSON
    Validate {
        /// Path to `foreign-derivation-graph-v1` JSON
        #[arg(long)]
        graph: PathBuf,

        /// Path to `foreign-package-index-v1` JSON
        #[arg(long = "package-index")]
        package_index: Option<PathBuf>,

        /// Path to translation policy JSON
        #[arg(long)]
        policy: PathBuf,

        /// Optional existing `foreign-derivation-import-receipt-v1` JSON to admit against the
        /// inputs
        #[arg(long)]
        receipt: Option<PathBuf>,
    },

    /// Emit a receipt-bound Mantle executable plan from lowered foreign import artifacts
    Plan {
        /// Path to `foreign-derivation-graph-v1` JSON
        #[arg(long)]
        graph: PathBuf,

        /// Path to `foreign-package-index-v1` JSON
        #[arg(long = "package-index")]
        package_index: PathBuf,

        /// Path to translation policy JSON
        #[arg(long)]
        policy: PathBuf,

        /// Package name or alias to select from the package index
        #[arg(long, default_value = DEFAULT_PACKAGE_NAME)]
        package: String,

        /// System to select from the package index
        #[arg(long, default_value = DEFAULT_SYSTEM)]
        system: String,

        /// Optional exported `mantle-foreign-execution-profile-v1` JSON
        #[arg(long = "execution-profile")]
        execution_profile: Option<PathBuf>,

        /// Optional realization route override: `cache-inputs-build-roots-v1` or
        /// `cache-inputs-build-roots-v2`
        #[arg(long = "realization-route")]
        realization_route: Option<String>,

        /// Write the accepted executable plan atomically to this path
        #[arg(long = "plan-out")]
        plan_out: Option<PathBuf>,

        /// Write the accepted import receipt atomically to this path
        #[arg(long = "receipt-out")]
        receipt_out: Option<PathBuf>,
    },

    /// Bind local source payloads into an admitted foreign source bundle
    PrepareSources {
        /// Path to `mantle-foreign-executable-plan-v1` JSON
        #[arg(long)]
        plan: PathBuf,

        /// Source payload mapping: `payload-id=/path/to/payload`
        #[arg(long = "source")]
        sources: Vec<String>,

        /// Pinned Determinate Nix Nario v2 archive supplying exact source requirements
        #[arg(long = "nario-v2")]
        nario_v2: Vec<PathBuf>,

        /// Accept unsigned Nario records as original-path provenance
        #[arg(long = "nario-trust-unsigned")]
        nario_trust_unsigned: bool,

        /// Trusted Nario PathInfo public keys (name:base64)
        #[arg(long = "nario-trusted-public-key", value_delimiter = ',')]
        nario_trusted_public_keys: Vec<String>,

        /// Write Nario source-projection evidence to this path
        #[arg(long = "nario-evidence-out")]
        nario_evidence_out: Option<PathBuf>,

        /// Write the source-bundle manifest atomically to this path
        #[arg(long)]
        out: PathBuf,
    },

    /// Realize an admitted executable plan through Mantle's scheduler and store
    Realize {
        /// Path to `mantle-foreign-executable-plan-v1` JSON
        #[arg(long)]
        plan: PathBuf,

        /// Path to the exact admitted `foreign-derivation-import-receipt-v1` JSON
        #[arg(long = "import-receipt")]
        import_receipt: PathBuf,

        /// Path to an admitted source-bundle manifest with foreign source bindings
        #[arg(long = "source-bundle")]
        source_bundle: PathBuf,

        /// Expected source-bundle manifest BLAKE3
        #[arg(long = "source-bundle-blake3")]
        source_bundle_blake3: String,

        /// Exported execution-profile JSON. Repeat for each profile ID in the plan
        #[arg(long = "execution-profile", required = true)]
        execution_profiles: Vec<PathBuf>,

        /// Cache-closure policy JSON. Required only for cache-only preserved plans
        #[arg(long = "cache-closure-policy")]
        cache_closure_policy: Option<PathBuf>,

        /// Selected root node ID. Repeat to select multiple roots. Defaults to all plan roots
        #[arg(long = "root")]
        roots: Vec<String>,

        /// Write the complete realization receipt atomically to this path
        #[arg(long = "receipt-out")]
        receipt_out: PathBuf,

        /// Maximum concurrent jobs
        #[arg(short = 'j', long = "jobs")]
        jobs: Option<u32>,

        /// `NIX_BUILD_CORES` for every build this realize runs (1..=64). Only accepted on
        /// route `cache-inputs-build-roots-v2`
        #[arg(
            long = "build-cores",
            default_value_t = DEFAULT_FOREIGN_BUILD_CORES,
            value_parser = clap::value_parser!(u32)
                .range(i64::from(FOREIGN_BUILD_CORES_MIN)..=i64::from(FOREIGN_BUILD_CORES_MAX)),
        )]
        build_cores: u32,

        /// Permit only cache URLs already bound into the executable plan
        #[arg(long = "substitute", conflicts_with = "no_substitute")]
        substitute: bool,

        /// Explicitly disable cache substitution
        #[arg(long = "no-substitute")]
        no_substitute: bool,

        /// Reject network fetch and cache substitution
        #[arg(long)]
        offline: bool,

        /// Request remote execution. This version rejects the request before store mutation
        #[arg(long)]
        remote: bool,

        /// Optional Nix-format signing key path
        #[arg(long = "signing-key")]
        signing_key: Option<PathBuf>,

        /// Additional builder public key accepted for reuse only (nix-name:base64). Repeatable
        #[arg(long = "trusted-builder-public-key")]
        trusted_builder_public_keys: Vec<String>,
    },

    /// Audit one realized foreign closure from signed PathInfo and castore facts
    Audit {
        /// Path to `mantle-foreign-executable-plan-v1` JSON
        #[arg(long)]
        plan: PathBuf,

        /// Path to the complete `mantle-foreign-realization-receipt-v1` JSON
        #[arg(long = "realization-receipt")]
        realization_receipt: PathBuf,

        /// Path to `mantle-foreign-provenance-policy-v1` JSON
        #[arg(long)]
        policy: PathBuf,

        /// Selected root node ID. Repeat for each audited root
        #[arg(long = "root", required = true)]
        roots: Vec<String>,

        /// Write `mantle-foreign-provenance-audit-v1` atomically to this path
        #[arg(long)]
        out: PathBuf,

        /// Optional Nix-format signing key path used to verify local PathInfo
        #[arg(long = "signing-key")]
        signing_key: Option<PathBuf>,
    },

    /// Lower explicit prefix-aware ATerm derivations into foreign import artifacts
    ProduceAterm {
        /// Declared source store prefix: `/nix/store` or `/gnu/store`
        #[arg(long = "source-prefix")]
        source_prefix: String,

        /// Explicit logical `.drv` path to ATerm file mapping:
        /// `/gnu/store/...drv=/path/to/file.drv`
        #[arg(long = "drv")]
        drv_files: Vec<String>,

        /// Directory containing direct child `*.drv` ATerm files named by store basename
        #[arg(long = "drv-dir")]
        drv_dir: Option<PathBuf>,

        /// Concrete root `.drv` path inside the provided derivation closure
        #[arg(long = "root-derivation")]
        root_derivation: String,

        /// Producer kind recorded in `foreign-derivation-graph-v1`
        #[arg(long = "producer-kind")]
        producer_kind: String,

        /// Package name to write into `foreign-package-index-v1`
        #[arg(long, default_value = DEFAULT_PACKAGE_NAME)]
        package: String,

        /// Package system to write into `foreign-package-index-v1`
        #[arg(long, default_value = DEFAULT_SYSTEM)]
        system: String,

        /// Producer identity or selected package provenance
        #[arg(long = "producer-identity")]
        producer_identity: String,

        /// Producer revision or provenance revision when known
        #[arg(long = "producer-revision", default_value = DEFAULT_PRODUCER_REVISION)]
        producer_revision: String,

        /// Binary cache hint URL to record as policy data on the selected root
        #[arg(long = "cache-url")]
        cache_urls: Vec<String>,

        /// Trust scope label associated with every `--cache-url` hint
        #[arg(long = "cache-trust-scope", default_value = DEFAULT_CACHE_TRUST_SCOPE)]
        cache_trust_scope: String,

        /// Unsupported frontend metadata class to carry in the package index
        #[arg(long = "unsupported-metadata-class")]
        unsupported_metadata_classes: Vec<String>,

        /// Directory where graph and package-index JSON artifacts are written
        #[arg(long = "out-dir")]
        out_dir: PathBuf,
    },

    /// Run a registered Nix producer backend (fix or host-nix) and lower its `.drv` closure
    ProduceBackend {
        /// Backend kind: `fix` or `host-nix`
        #[arg(long)]
        backend: String,

        /// Absolute path to the backend binary (Mantle-built fix binary, or nix-instantiate)
        #[arg(long = "backend-binary")]
        backend_binary: PathBuf,

        /// Version fact recorded for the backend binary
        #[arg(long = "backend-version")]
        backend_version: String,

        /// Nix file to instantiate
        #[arg(long, conflicts_with = "expr")]
        file: Option<PathBuf>,

        /// Inline Nix expression text to instantiate
        #[arg(long)]
        expr: Option<String>,

        /// Attribute path to select from the evaluated value
        #[arg(long)]
        attribute: Option<String>,

        /// String evaluation argument as key=value; repeat for multiple arguments
        #[arg(long = "arg")]
        eval_args: Vec<String>,

        /// Package name to write into `foreign-package-index-v1`
        #[arg(long, default_value = DEFAULT_PACKAGE_NAME)]
        package: String,

        /// Package system to write into `foreign-package-index-v1`
        #[arg(long, default_value = DEFAULT_SYSTEM)]
        system: String,

        /// Owned scratch directory for the run; created when absent
        #[arg(long = "work-dir")]
        work_dir: PathBuf,

        /// Wall-time budget in milliseconds for the backend run
        #[arg(long = "wall-time-ms-max")]
        wall_time_ms_max: Option<u64>,

        /// Address-space limit in bytes for the backend process
        #[arg(long = "memory-bytes-max")]
        memory_bytes_max: Option<u64>,

        /// Total `.drv` closure byte budget
        #[arg(long = "output-bytes-max")]
        output_bytes_max: Option<u64>,

        /// `.drv` closure file count budget
        #[arg(long = "drv-file-count-max")]
        drv_file_count_max: Option<u32>,

        /// Directory where graph and package-index JSON artifacts are written
        #[arg(long = "out-dir")]
        out_dir: PathBuf,
    },

    /// Lower concrete Nix derivation facts into foreign import artifacts
    ProduceNix {
        /// Path to `nix derivation show --recursive --json`-style closure JSON
        #[arg(long = "derivation-json")]
        derivation_json: Option<PathBuf>,

        /// Explicit logical `.drv` path to ATerm file mapping:
        /// `/nix/store/...drv=/path/to/file.drv`
        #[arg(long = "drv")]
        drv_files: Vec<String>,

        /// Directory containing direct child `*.drv` ATerm files named by Nix store basename
        #[arg(long = "drv-dir")]
        drv_dir: Option<PathBuf>,

        /// Concrete root `.drv` path inside the provided derivation closure
        #[arg(long = "root-derivation")]
        root_derivation: String,

        /// Package name to write into `foreign-package-index-v1`
        #[arg(long, default_value = DEFAULT_PACKAGE_NAME)]
        package: String,

        /// Package system to write into `foreign-package-index-v1`
        #[arg(long, default_value = DEFAULT_SYSTEM)]
        system: String,

        /// Producer identity or selected nixpkgs attribute provenance
        #[arg(long = "producer-identity")]
        producer_identity: String,

        /// Producer revision, lock identity, or provenance revision when known
        #[arg(long = "producer-revision", default_value = DEFAULT_PRODUCER_REVISION)]
        producer_revision: String,

        /// Binary cache hint URL to record as policy data on the selected root
        #[arg(long = "cache-url")]
        cache_urls: Vec<String>,

        /// Trust scope label associated with every `--cache-url` hint
        #[arg(long = "cache-trust-scope", default_value = DEFAULT_CACHE_TRUST_SCOPE)]
        cache_trust_scope: String,

        /// Unsupported frontend metadata class to carry in the package index
        #[arg(long = "unsupported-metadata-class")]
        unsupported_metadata_classes: Vec<String>,

        /// Directory where graph and package-index JSON artifacts are written
        #[arg(long = "out-dir")]
        out_dir: PathBuf,
    },
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct ForeignImportCliReport {
    schema: String,
    command: String,
    verdict: String,
    accepted: bool,
    diagnostics: Vec<ImportDiagnostic>,
    receipt: Option<ImportReceipt>,
    plan: Option<ForeignExecutablePlan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    producer_artifacts: Option<ProducerArtifactReport>,
    non_claims: Vec<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct ProducerArtifactReport {
    graph_path: String,
    package_index_path: String,
}

struct ForeignPlanRequest<'a> {
    graph_path: &'a Path,
    index_path: &'a Path,
    policy_path: &'a Path,
    package: &'a str,
    system: &'a str,
    execution_profile_path: Option<&'a Path>,
    realization_route: Option<&'a str>,
    plan_out: Option<&'a Path>,
    receipt_out: Option<&'a Path>,
    json: bool,
}

struct AtermProducerRequest<'a> {
    source_prefix: &'a str,
    drv_file_specs: &'a [String],
    drv_dir: Option<&'a Path>,
    root_derivation: &'a str,
    producer_kind: &'a str,
    package: &'a str,
    system: &'a str,
    producer_identity: &'a str,
    producer_revision: &'a str,
    cache_urls: &'a [String],
    cache_trust_scope: &'a str,
    unsupported_metadata_classes: &'a [String],
    out_dir: &'a Path,
    json: bool,
}

struct NixProducerRequest<'a> {
    derivation_json_path: Option<&'a Path>,
    drv_file_specs: &'a [String],
    drv_dir: Option<&'a Path>,
    root_derivation: &'a str,
    package: &'a str,
    system: &'a str,
    producer_identity: &'a str,
    producer_revision: &'a str,
    cache_urls: &'a [String],
    cache_trust_scope: &'a str,
    unsupported_metadata_classes: &'a [String],
    out_dir: &'a Path,
    json: bool,
}

struct BackendProducerCliRequest<'a> {
    backend: &'a str,
    backend_binary: &'a Path,
    backend_version: &'a str,
    file: Option<&'a Path>,
    expr: Option<&'a str>,
    attribute: Option<&'a str>,
    eval_args: &'a [String],
    package: &'a str,
    system: &'a str,
    work_dir: &'a Path,
    wall_time_ms_max: Option<u64>,
    memory_bytes_max: Option<u64>,
    output_bytes_max: Option<u64>,
    drv_file_count_max: Option<u32>,
    out_dir: &'a Path,
    json: bool,
}

struct JsonReadRequest<'a> {
    path: &'a Path,
    artifact: &'a str,
    command: &'a str,
}

pub(crate) struct ForeignImportContext<'a> {
    pub(crate) output_dir: &'a Path,
    pub(crate) state_dir: &'a Path,
    pub(crate) backend: crunch_store::StoreBackend,
    pub(crate) base_state_dirs: &'a [PathBuf],
    pub(crate) source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
    pub(crate) source_bundle_bytes_max: u64,
    pub(crate) verbose: bool,
    pub(crate) json: bool,
}

struct ForeignAuditCommandRequest<'a> {
    plan_path: &'a Path,
    realization_receipt_path: &'a Path,
    policy_path: &'a Path,
    selected_roots: &'a [String],
    output_path: &'a Path,
    signing_key_path: Option<&'a Path>,
}

struct ForeignRealizeCommandRequest<'a> {
    plan_path: &'a Path,
    import_receipt_path: &'a Path,
    source_bundle_path: &'a Path,
    source_bundle_blake3: &'a str,
    execution_profile_paths: &'a [PathBuf],
    cache_closure_policy_path: Option<&'a Path>,
    selected_roots: &'a [String],
    receipt_out: &'a Path,
    jobs: Option<u32>,
    build_cores: u32,
    substitute: bool,
    no_substitute: bool,
    offline: bool,
    remote: bool,
    signing_key_path: Option<&'a Path>,
    trusted_builder_public_keys: &'a [String],
}

fn foreign_read_limit(action: &ForeignImportAction) -> Result<Option<u32>, RunError> {
    let read_limit = match action {
        ForeignImportAction::Validate {
            package_index, receipt, ..
        } => 2 + u32::from(package_index.is_some()) + u32::from(receipt.is_some()),
        ForeignImportAction::Plan { execution_profile, .. } => 3 + u32::from(execution_profile.is_some()),
        ForeignImportAction::PrepareSources { .. } => MAX_FOREIGN_READ_CALLS,
        ForeignImportAction::Realize {
            execution_profiles,
            cache_closure_policy,
            ..
        } => 7u32
            .checked_add(
                u32::try_from(execution_profiles.len())
                    .map_err(|_| RunError::Internal("foreign execution profile count exceeds u32".to_string()))?,
            )
            .and_then(|count| count.checked_add(u32::from(cache_closure_policy.is_some())))
            .ok_or_else(|| RunError::Internal("foreign realization read count overflow".to_string()))?,
        ForeignImportAction::Audit { .. } => 5,
        // A producer reads its closure inputs as one logical phase and publishes both artifacts into one directory.
        ForeignImportAction::ProduceAterm { .. }
        | ForeignImportAction::ProduceBackend { .. }
        | ForeignImportAction::ProduceNix { .. } => 1,
    };
    if read_limit > MAX_FOREIGN_READ_CALLS {
        return Err(RunError::Internal("foreign input read count exceeds limit".to_string()));
    }
    Ok(Some(read_limit))
}

/// Declared foreign-import file writes as (effect name, path, file bound), and whether the store is
/// written.
type ForeignEffectOutputs = (Vec<(&'static str, PathBuf, u32)>, bool);

fn foreign_effect_outputs(
    action: &ForeignImportAction,
    context: &ForeignImportContext<'_>,
) -> Option<ForeignEffectOutputs> {
    let outputs = match action {
        ForeignImportAction::Validate { .. } => (Vec::new(), false),
        ForeignImportAction::Plan {
            plan_out, receipt_out, ..
        } => (
            plan_out
                .as_deref()
                .map(|path| ("foreign-executable-plan", path.to_path_buf(), 1))
                .into_iter()
                .chain(receipt_out.as_deref().map(|path| ("foreign-import-receipt", path.to_path_buf(), 1)))
                .collect(),
            false,
        ),
        ForeignImportAction::PrepareSources {
            nario_evidence_out,
            out,
            nario_v2,
            ..
        } => (
            nario_evidence_out
                .as_deref()
                .map(|path| ("foreign-nario-evidence", path.to_path_buf(), 1))
                .into_iter()
                .chain(std::iter::once(("foreign-source-bundle", out.clone(), 1)))
                .collect(),
            !nario_v2.is_empty(),
        ),
        ForeignImportAction::Realize { receipt_out, plan, .. } => {
            let mut writes = vec![("foreign-realization-receipt", receipt_out.clone(), 1)];
            // The route lives in the plan JSON, so size the v2-only state writes from that
            // command input before the effect plan is declared. The read is already covered
            // by `foreign-input-read`; a plan that cannot be read adds no effect and fails
            // later with the real diagnostic.
            if let Some(bound) = realization_effect_bounds(plan) {
                writes.push((
                    REALIZATION_LOCKS_EFFECT,
                    crate::foreign_realization_shell::root_lock_dir(context.state_dir),
                    bound,
                ));
                writes.push((
                    REALIZATION_BUILT_ROOT_INDEX_EFFECT,
                    crate::foreign_realization_shell::built_root_index_dir(context.state_dir),
                    bound,
                ));
            }
            (writes, true)
        }
        ForeignImportAction::Audit { out, .. } => (vec![("foreign-audit-receipt", out.clone(), 1)], true),
        ForeignImportAction::ProduceAterm { out_dir, .. }
        | ForeignImportAction::ProduceBackend { out_dir, .. }
        | ForeignImportAction::ProduceNix { out_dir, .. } => {
            (vec![(PRODUCER_ARTIFACTS_EFFECT, out_dir.clone(), 1)], false)
        }
    };
    Some(outputs)
}

/// Bound the v2-only realize state writes by the plan's selected root count.
fn realization_effect_bounds(plan_path: &Path) -> Option<u32> {
    let bytes = fs::read(plan_path).ok()?;
    let hint: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let object = hint.as_object()?;
    let route = object.get("realization_route")?.as_str()?;
    if route != crate::foreign_executable_plan::CACHE_INPUTS_BUILD_OR_REUSE_ROUTE {
        return None;
    }
    let root_len = match object.get("roots") {
        None => 0,
        Some(value) => value.as_array()?.len(),
    };
    let root_count = u32::try_from(root_len).ok()?;
    Some(root_count.max(1))
}

// r[impl application_architecture.effect_observation_boundary]
fn foreign_effect_plan(
    action: &ForeignImportAction,
    context: &ForeignImportContext<'_>,
) -> Result<Option<mantle_application_contract::EffectPlan>, RunError> {
    use mantle_application_contract::CommandFamily;
    use mantle_application_contract::EffectKind;
    use mantle_application_contract::EffectMeasure;
    use mantle_application_contract::EffectSpec;
    use mantle_application_contract::ExpectedOutput;
    let Some(read_limit) = foreign_read_limit(action)? else {
        return Ok(None);
    };
    let Some((writes, store)) = foreign_effect_outputs(action, context) else {
        return Ok(None);
    };
    let paths = writes.iter().map(|(_, path, _)| path.display().to_string()).collect::<Vec<_>>();
    let store_identity = (store && !matches!(action, ForeignImportAction::PrepareSources { .. }))
        .then(|| context.state_dir.display().to_string());
    let mut specs = vec![EffectSpec {
        effect_id: "foreign-input-read",
        kind: EffectKind::ReadFiles,
        limit: EffectMeasure::Calls(read_limit),
        expected_output: ExpectedOutput::None,
    }];
    if store {
        specs.push(EffectSpec {
            effect_id: "foreign-store-access",
            kind: EffectKind::StoreAccess,
            limit: EffectMeasure::Calls(1),
            expected_output: store_identity.as_deref().map_or(ExpectedOutput::None, ExpectedOutput::Identity),
        });
    }
    for ((id, _, calls), path) in writes.iter().zip(&paths) {
        specs.push(EffectSpec {
            effect_id: id,
            kind: EffectKind::WriteFiles,
            limit: EffectMeasure::Calls(*calls),
            expected_output: ExpectedOutput::Identity(path),
        });
    }
    mantle_application_contract::plan_effects(CommandFamily::SourceProvenance, &specs)
        .map(Some)
        .map_err(|error| RunError::Internal(format!("foreign effect plan rejected: {}", error.code())))
}

fn foreign_observation(
    id: &str,
    kind: mantle_application_contract::EffectKind,
    path: Option<&Path>,
    success: bool,
    calls: u32,
) -> mantle_application_contract::Observation {
    use mantle_application_contract::EffectId;
    use mantle_application_contract::EffectMeasure;
    use mantle_application_contract::EffectOutput;
    use mantle_application_contract::Observation;
    use mantle_application_contract::ObservationStatus;
    Observation {
        effect_id: EffectId(id.to_string()),
        kind,
        status: if success {
            ObservationStatus::Succeeded
        } else {
            ObservationStatus::Failed
        },
        output: match (success, path) {
            (true, Some(path)) => EffectOutput::Identity(path.display().to_string()),
            _ => EffectOutput::None,
        },
        usage: EffectMeasure::Calls(calls),
        diagnostics_code: (!success).then(|| "foreign-effect-failed".to_string()),
    }
}

fn classify_foreign_observations(
    plan: &mantle_application_contract::EffectPlan,
    observations: &[mantle_application_contract::Observation],
    expected_failure: bool,
) -> Result<(), RunError> {
    use mantle_application_contract::ApplicationOutcome;
    match mantle_application_contract::classify_observations(plan, observations) {
        ApplicationOutcome::Completed if !expected_failure => Ok(()),
        ApplicationOutcome::Failed { .. } if expected_failure => Ok(()),
        outcome => Err(RunError::Internal(format!("foreign effect observations contradict plan: {outcome:?}"))),
    }
}
/// A skipped output is an observed non-invocation, never a fabricated write.
fn foreign_skipped_write(id: &str) -> mantle_application_contract::Observation {
    use mantle_application_contract::EffectId;
    use mantle_application_contract::EffectKind;
    use mantle_application_contract::EffectMeasure;
    use mantle_application_contract::EffectOutput;
    use mantle_application_contract::Observation;
    use mantle_application_contract::ObservationStatus;
    Observation {
        effect_id: EffectId(id.to_string()),
        kind: EffectKind::WriteFiles,
        status: ObservationStatus::Skipped,
        output: EffectOutput::None,
        usage: EffectMeasure::Calls(0),
        diagnostics_code: Some("foreign-plan-rejected".to_string()),
    }
}

struct ForeignEffectsSummary<'a> {
    is_read_ok: bool,
    read_calls: u32,
    store_ok: Option<(Option<&'a Path>, bool)>,
    written: &'a [(&'a str, &'a Path)],
    is_rejected: bool,
}

struct ForeignReportEmission<'a> {
    is_json: bool,
    is_read_ok: bool,
    read_calls: u32,
    written: &'a [(&'a str, &'a Path)],
}

fn foreign_finish_effects(
    plan: &mantle_application_contract::EffectPlan,
    summary: ForeignEffectsSummary<'_>,
) -> Result<(), RunError> {
    use mantle_application_contract::EffectKind;
    let mut observations = Vec::with_capacity(plan.effects.len());
    observations.push(foreign_observation(
        "foreign-input-read",
        EffectKind::ReadFiles,
        None,
        summary.is_read_ok,
        summary.read_calls,
    ));
    if let Some((state_dir, success)) = summary.store_ok {
        observations.push(foreign_observation("foreign-store-access", EffectKind::StoreAccess, state_dir, success, 1));
    } else if plan.effects.iter().any(|effect| effect.kind == EffectKind::StoreAccess) {
        observations.push(mantle_application_contract::Observation {
            effect_id: mantle_application_contract::EffectId("foreign-store-access".to_string()),
            kind: EffectKind::StoreAccess,
            status: mantle_application_contract::ObservationStatus::Skipped,
            output: mantle_application_contract::EffectOutput::None,
            usage: mantle_application_contract::EffectMeasure::Calls(0),
            diagnostics_code: Some("foreign-input-rejected".to_string()),
        });
    }
    for effect in plan.effects.iter().filter(|effect| effect.kind == EffectKind::WriteFiles) {
        let id = effect.effect_id.0.as_str();
        if let Some((_, path)) = summary.written.iter().find(|(observed_id, _)| *observed_id == id) {
            observations.push(foreign_observation(id, EffectKind::WriteFiles, Some(path), true, 1));
        } else {
            observations.push(foreign_skipped_write(id));
        }
    }
    let is_expected_failure = !summary.is_read_ok
        || (summary.is_rejected
            && (summary.store_ok.is_some_and(|(_, success)| !success)
                || observations
                    .iter()
                    .any(|observed| observed.status == mantle_application_contract::ObservationStatus::Skipped)));
    classify_foreign_observations(plan, &observations, is_expected_failure)
}

fn emit_foreign_report(
    plan: &mantle_application_contract::EffectPlan,
    report: ForeignImportCliReport,
    emission: ForeignReportEmission<'_>,
) -> Result<(), RunError> {
    foreign_finish_effects(plan, ForeignEffectsSummary {
        is_read_ok: emission.is_read_ok,
        read_calls: emission.read_calls,
        store_ok: None,
        written: emission.written,
        is_rejected: !report.accepted,
    })?;
    emit_report(report, emission.is_json)
}
/// Effects of the five application operations are mediated by this host port.
trait ForeignEffectPort {
    fn read_calls(&self) -> u32;
    fn output_exists(&self, path: &Path) -> Result<bool, RunError>;
    fn read<T: DeserializeOwned>(
        &self,
        request: JsonReadRequest<'_>,
    ) -> Result<Result<T, Box<ForeignImportCliReport>>, RunError>;
    fn read_with_limit<T: DeserializeOwned>(
        &self,
        request: JsonReadRequest<'_>,
        max_bytes: u64,
    ) -> Result<Result<T, Box<ForeignImportCliReport>>, RunError>;
    fn publish<T: Serialize>(&self, path: &Path, value: &T, artifact: &str) -> Result<(), RunError>;
    fn verify_written<T: DeserializeOwned + PartialEq>(
        &self,
        path: &Path,
        expected: &T,
        artifact: &str,
        command: &str,
    ) -> Result<(), RunError>;
    fn publish_nario(&self, path: &Path, evidence: &NarioSourcePreparationEvidence) -> Result<(), RunError>;
    fn verify_nario(&self, path: &Path, evidence: &NarioSourcePreparationEvidence) -> Result<(), RunError>;
    fn prepare_nario(
        &self,
        plan: &ForeignExecutablePlan,
        paths: &[PathBuf],
        trust_unsigned: bool,
        trusted_keys: &[String],
        backend: crunch_store::StoreBackend,
    ) -> Result<(tempfile::TempDir, Vec<ForeignSourcePathBinding>, NarioSourcePreparationEvidence), RunError>;
    fn plan_source_bundle(
        &self,
        requirements: &[crate::foreign_graph_compiler::CompiledSourceRequirement],
        bindings: &[ForeignSourcePathBinding],
        store_prefix: &str,
    ) -> Result<SourceBundleManifest, RunError>;
    fn load_existing_key(
        &self,
        explicit_path: Option<&Path>,
        state_dir: &Path,
    ) -> Result<(crunch_build::signing::KeyPair, PathBuf), RunError>;
    fn load_or_generate_key(
        &self,
        explicit_path: Option<&Path>,
        state_dir: &Path,
        emit_human: bool,
    ) -> Result<crunch_build::signing::KeyPair, RunError>;
    fn preflight_store(
        &self,
        backend: crunch_store::StoreBackend,
        state_dir: &Path,
        store_prefix: &str,
        base_state_dirs: &[PathBuf],
        source_admission: Option<&dyn crunch_store::StoreSourceAdmission>,
    ) -> Result<(), RunError>;
    fn realize(
        &self,
        request: ForeignRealizationRequest<'_>,
    ) -> Result<crate::foreign_realization_shell::ForeignRealizationOutcome, RunError>;
    fn audit(&self, request: ForeignProvenanceAuditRequest<'_>) -> Result<ForeignProvenanceAuditReceipt, RunError>;
}

struct ForeignHostPort {
    read_calls: Cell<u32>,
    read_limit: u32,
}

impl ForeignHostPort {
    fn admit_reads(&self, additional: u32) -> Result<(), RunError> {
        let next = self
            .read_calls
            .get()
            .checked_add(additional)
            .ok_or_else(|| RunError::Internal("foreign port read count overflow".to_string()))?;
        if next > self.read_limit {
            return Err(RunError::Internal("foreign port exceeded admitted read limit".to_string()));
        }
        self.read_calls.set(next);
        Ok(())
    }
}

impl ForeignEffectPort for ForeignHostPort {
    fn read_calls(&self) -> u32 {
        self.read_calls.get()
    }
    fn output_exists(&self, path: &Path) -> Result<bool, RunError> {
        self.admit_reads(1)?;
        Ok(path.exists())
    }

    fn read<T: DeserializeOwned>(
        &self,
        request: JsonReadRequest<'_>,
    ) -> Result<Result<T, Box<ForeignImportCliReport>>, RunError> {
        self.admit_reads(1)?;
        read_json(request)
    }
    fn read_with_limit<T: DeserializeOwned>(
        &self,
        request: JsonReadRequest<'_>,
        max_bytes: u64,
    ) -> Result<Result<T, Box<ForeignImportCliReport>>, RunError> {
        self.admit_reads(1)?;
        read_json_with_limit(request, max_bytes)
    }

    fn publish<T: Serialize>(&self, path: &Path, value: &T, artifact: &str) -> Result<(), RunError> {
        write_json_atomically(path, value, artifact)
    }
    fn verify_written<T: DeserializeOwned + PartialEq>(
        &self,
        path: &Path,
        expected: &T,
        artifact: &str,
        command: &str,
    ) -> Result<(), RunError> {
        verify_foreign_written(path, expected, artifact, command)
    }
    fn publish_nario(&self, path: &Path, evidence: &NarioSourcePreparationEvidence) -> Result<(), RunError> {
        write_json_atomically(path, evidence, "Nario source preparation evidence")
    }
    fn verify_nario(&self, path: &Path, evidence: &NarioSourcePreparationEvidence) -> Result<(), RunError> {
        verify_foreign_nario_evidence(path, evidence)
    }

    fn prepare_nario(
        &self,
        plan: &ForeignExecutablePlan,
        paths: &[PathBuf],
        trust_unsigned: bool,
        trusted_keys: &[String],
        backend: crunch_store::StoreBackend,
    ) -> Result<(tempfile::TempDir, Vec<ForeignSourcePathBinding>, NarioSourcePreparationEvidence), RunError> {
        self.admit_reads(
            u32::try_from(paths.len())
                .map_err(|_| RunError::Internal("foreign Nario archive count exceeds u32".to_string()))?,
        )?;
        prepare_nario_sources(plan, paths, trust_unsigned, trusted_keys, backend)
    }
    fn plan_source_bundle(
        &self,
        requirements: &[crate::foreign_graph_compiler::CompiledSourceRequirement],
        bindings: &[ForeignSourcePathBinding],
        store_prefix: &str,
    ) -> Result<SourceBundleManifest, RunError> {
        self.admit_reads(
            u32::try_from(bindings.len())
                .map_err(|_| RunError::Internal("foreign source binding count exceeds u32".to_string()))?,
        )?;
        plan_bound_foreign_source_bundle(requirements, bindings, store_prefix)
    }

    fn load_existing_key(
        &self,
        explicit_path: Option<&Path>,
        state_dir: &Path,
    ) -> Result<(crunch_build::signing::KeyPair, PathBuf), RunError> {
        self.admit_reads(1)?;
        crate::signing_key::load_existing_signing_keypair(explicit_path, state_dir)
    }

    fn load_or_generate_key(
        &self,
        explicit_path: Option<&Path>,
        state_dir: &Path,
        emit_human: bool,
    ) -> Result<crunch_build::signing::KeyPair, RunError> {
        let key_path = explicit_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| crate::signing_key::default_signing_key_path(state_dir));
        self.admit_reads(1)?;
        let has_existing_key = key_path.exists();
        self.admit_reads(1)?;
        let keypair = crate::signing_key::load_or_generate_signing_keypair(explicit_path, state_dir, emit_human)?;
        if !has_existing_key {
            self.admit_reads(1)?;
            let (observed, _) = crate::signing_key::load_existing_signing_keypair(Some(&key_path), state_dir)?;
            if observed.verifying_key != keypair.verifying_key {
                return Err(RunError::Internal(format!(
                    "foreign generated signing key readback differs at {}",
                    key_path.display()
                )));
            }
        }
        Ok(keypair)
    }
    fn preflight_store(
        &self,
        backend: crunch_store::StoreBackend,
        state_dir: &Path,
        store_prefix: &str,
        base_state_dirs: &[PathBuf],
        source_admission: Option<&dyn crunch_store::StoreSourceAdmission>,
    ) -> Result<(), RunError> {
        crunch_store::StoreConfig::preflight_backend_identity_for(
            backend,
            state_dir,
            store_prefix,
            base_state_dirs,
            source_admission,
        )
        .map_err(|error| RunError::Internal(format!("opening store: {error}")))
    }

    fn realize(
        &self,
        request: ForeignRealizationRequest<'_>,
    ) -> Result<crate::foreign_realization_shell::ForeignRealizationOutcome, RunError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|error| RunError::Internal(format!("creating foreign realization runtime: {error}")))?;
        runtime.block_on(realize_foreign_plan(request))
    }

    fn audit(&self, request: ForeignProvenanceAuditRequest<'_>) -> Result<ForeignProvenanceAuditReceipt, RunError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|error| RunError::Internal(format!("creating foreign provenance audit runtime: {error}")))?;
        runtime.block_on(audit_foreign_realization(request))
    }
}

pub(crate) fn cmd_foreign_import(
    action: ForeignImportAction,
    context: ForeignImportContext<'_>,
) -> Result<(), RunError> {
    cmd_foreign_import_with_observation(action, context, |_| Ok(()))
}

struct ForeignValidateRequest<'a> {
    graph_path: &'a Path,
    index_path: Option<&'a Path>,
    policy_path: &'a Path,
    receipt_path: Option<&'a Path>,
    is_json: bool,
}

fn resolve_foreign_read_limit(effect_plan: &mantle_application_contract::EffectPlan) -> u32 {
    effect_plan
        .effects
        .iter()
        .find(|effect| effect.effect_id.0 == "foreign-input-read")
        .and_then(|effect| {
            if let mantle_application_contract::EffectMeasure::Calls(count) = effect.limit {
                Some(count)
            } else {
                None
            }
        })
        .unwrap_or(1)
}

/// Observe the persisted realization before either CLI branch reports it.
pub(crate) fn cmd_foreign_import_with_observation(
    action: ForeignImportAction,
    context: ForeignImportContext<'_>,
    on_realize: impl FnOnce(&crate::foreign_realization_receipt::ForeignRealizationReceiptAny) -> Result<(), RunError>,
) -> Result<(), RunError> {
    let is_json = context.json;
    let effect_plan = foreign_effect_plan(&action, &context)?
        .ok_or_else(|| RunError::Internal("foreign import effect plan is missing".to_string()))?;
    let port = ForeignHostPort {
        read_calls: Cell::new(0),
        read_limit: resolve_foreign_read_limit(&effect_plan),
    };
    match action {
        ForeignImportAction::Validate { .. } => dispatch_validate_action(action, is_json, &effect_plan, &port),
        ForeignImportAction::Plan { .. } => dispatch_plan_action(action, is_json, &effect_plan, &port),
        ForeignImportAction::PrepareSources { .. } => {
            dispatch_prepare_sources_action(action, &context, &effect_plan, &port)
        }
        ForeignImportAction::Realize { .. } => {
            dispatch_realize_action(action, &context, &effect_plan, &port, on_realize)
        }
        ForeignImportAction::Audit { .. } => dispatch_audit_action(action, &context, &effect_plan, &port),
        ForeignImportAction::ProduceAterm { .. } => dispatch_produce_aterm_action(action, is_json, &effect_plan),
        ForeignImportAction::ProduceBackend { .. } => dispatch_produce_backend_action(action, is_json, &effect_plan),
        ForeignImportAction::ProduceNix { .. } => dispatch_produce_nix_action(action, is_json, &effect_plan),
    }
}

fn dispatch_validate_action(
    action: ForeignImportAction,
    is_json: bool,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<(), RunError> {
    let ForeignImportAction::Validate {
        graph,
        package_index,
        policy,
        receipt,
    } = action
    else {
        return Err(RunError::Internal("expected foreign validate action".to_string()));
    };
    run_validate(
        ForeignValidateRequest {
            graph_path: &graph,
            index_path: package_index.as_deref(),
            policy_path: &policy,
            receipt_path: receipt.as_deref(),
            is_json,
        },
        effect_plan,
        port,
    )
}

fn dispatch_plan_action(
    action: ForeignImportAction,
    is_json: bool,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<(), RunError> {
    let ForeignImportAction::Plan {
        graph,
        package_index,
        policy,
        package,
        system,
        execution_profile,
        realization_route,
        plan_out,
        receipt_out,
    } = action
    else {
        return Err(RunError::Internal("expected foreign plan action".to_string()));
    };
    run_plan(
        ForeignPlanRequest {
            graph_path: &graph,
            index_path: &package_index,
            policy_path: &policy,
            package: &package,
            system: &system,
            execution_profile_path: execution_profile.as_deref(),
            realization_route: realization_route.as_deref(),
            plan_out: plan_out.as_deref(),
            receipt_out: receipt_out.as_deref(),
            json: is_json,
        },
        effect_plan,
        port,
    )
}

fn dispatch_prepare_sources_action(
    action: ForeignImportAction,
    context: &ForeignImportContext<'_>,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<(), RunError> {
    let ForeignImportAction::PrepareSources {
        plan,
        sources,
        nario_v2,
        nario_trust_unsigned,
        nario_trusted_public_keys,
        nario_evidence_out,
        out,
    } = action
    else {
        return Err(RunError::Internal("expected foreign prepare-sources action".to_string()));
    };
    run_prepare_sources(
        ForeignPrepareSourcesRequest {
            plan_path: &plan,
            source_specs: &sources,
            nario_paths: &nario_v2,
            is_nario_trust_unsigned: nario_trust_unsigned,
            nario_trusted_public_keys: &nario_trusted_public_keys,
            nario_evidence_out: nario_evidence_out.as_deref(),
            output_path: &out,
            backend: context.backend,
            is_json: context.json,
        },
        effect_plan,
        port,
    )
}

fn dispatch_realize_action(
    action: ForeignImportAction,
    context: &ForeignImportContext<'_>,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
    on_realize: impl FnOnce(&crate::foreign_realization_receipt::ForeignRealizationReceiptAny) -> Result<(), RunError>,
) -> Result<(), RunError> {
    let ForeignImportAction::Realize {
        plan,
        import_receipt,
        source_bundle,
        source_bundle_blake3,
        execution_profiles,
        cache_closure_policy,
        roots,
        receipt_out,
        jobs,
        build_cores,
        substitute,
        no_substitute,
        offline,
        remote,
        signing_key,
        trusted_builder_public_keys,
    } = action
    else {
        return Err(RunError::Internal("expected foreign realize action".to_string()));
    };
    run_realize(
        ForeignRealizeCommandRequest {
            plan_path: &plan,
            import_receipt_path: &import_receipt,
            source_bundle_path: &source_bundle,
            source_bundle_blake3: &source_bundle_blake3,
            execution_profile_paths: &execution_profiles,
            cache_closure_policy_path: cache_closure_policy.as_deref(),
            selected_roots: &roots,
            receipt_out: &receipt_out,
            jobs,
            build_cores,
            substitute,
            no_substitute,
            offline,
            remote,
            signing_key_path: signing_key.as_deref(),
            trusted_builder_public_keys: &trusted_builder_public_keys,
        },
        context,
        effect_plan,
        port,
        on_realize,
    )
}

fn dispatch_audit_action(
    action: ForeignImportAction,
    context: &ForeignImportContext<'_>,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<(), RunError> {
    let ForeignImportAction::Audit {
        plan,
        realization_receipt,
        policy,
        roots,
        out,
        signing_key,
    } = action
    else {
        return Err(RunError::Internal("expected foreign audit action".to_string()));
    };
    run_audit(
        ForeignAuditCommandRequest {
            plan_path: &plan,
            realization_receipt_path: &realization_receipt,
            policy_path: &policy,
            selected_roots: &roots,
            output_path: &out,
            signing_key_path: signing_key.as_deref(),
        },
        context,
        effect_plan,
        port,
    )
}

fn dispatch_produce_aterm_action(
    action: ForeignImportAction,
    is_json: bool,
    effect_plan: &mantle_application_contract::EffectPlan,
) -> Result<(), RunError> {
    let ForeignImportAction::ProduceAterm {
        source_prefix,
        drv_files,
        drv_dir,
        root_derivation,
        producer_kind,
        package,
        system,
        producer_identity,
        producer_revision,
        cache_urls,
        cache_trust_scope,
        unsupported_metadata_classes,
        out_dir,
    } = action
    else {
        return Err(RunError::Internal("expected foreign produce-aterm action".to_string()));
    };
    run_produce_aterm(
        AtermProducerRequest {
            source_prefix: &source_prefix,
            drv_file_specs: &drv_files,
            drv_dir: drv_dir.as_deref(),
            root_derivation: &root_derivation,
            producer_kind: &producer_kind,
            package: &package,
            system: &system,
            producer_identity: &producer_identity,
            producer_revision: &producer_revision,
            cache_urls: &cache_urls,
            cache_trust_scope: &cache_trust_scope,
            unsupported_metadata_classes: &unsupported_metadata_classes,
            out_dir: &out_dir,
            json: is_json,
        },
        effect_plan,
    )
}

fn dispatch_produce_backend_action(
    action: ForeignImportAction,
    is_json: bool,
    effect_plan: &mantle_application_contract::EffectPlan,
) -> Result<(), RunError> {
    let ForeignImportAction::ProduceBackend {
        backend,
        backend_binary,
        backend_version,
        file,
        expr,
        attribute,
        eval_args,
        package,
        system,
        work_dir,
        wall_time_ms_max,
        memory_bytes_max,
        output_bytes_max,
        drv_file_count_max,
        out_dir,
    } = action
    else {
        return Err(RunError::Internal("expected foreign produce-backend action".to_string()));
    };
    run_produce_backend(
        BackendProducerCliRequest {
            backend: &backend,
            backend_binary: &backend_binary,
            backend_version: &backend_version,
            file: file.as_deref(),
            expr: expr.as_deref(),
            attribute: attribute.as_deref(),
            eval_args: &eval_args,
            package: &package,
            system: &system,
            work_dir: &work_dir,
            wall_time_ms_max,
            memory_bytes_max,
            output_bytes_max,
            drv_file_count_max,
            out_dir: &out_dir,
            json: is_json,
        },
        effect_plan,
    )
}

fn dispatch_produce_nix_action(
    action: ForeignImportAction,
    is_json: bool,
    effect_plan: &mantle_application_contract::EffectPlan,
) -> Result<(), RunError> {
    let ForeignImportAction::ProduceNix {
        derivation_json,
        drv_files,
        drv_dir,
        root_derivation,
        package,
        system,
        producer_identity,
        producer_revision,
        cache_urls,
        cache_trust_scope,
        unsupported_metadata_classes,
        out_dir,
    } = action
    else {
        return Err(RunError::Internal("expected foreign produce-nix action".to_string()));
    };
    run_produce_nix(
        NixProducerRequest {
            derivation_json_path: derivation_json.as_deref(),
            drv_file_specs: &drv_files,
            drv_dir: drv_dir.as_deref(),
            root_derivation: &root_derivation,
            package: &package,
            system: &system,
            producer_identity: &producer_identity,
            producer_revision: &producer_revision,
            cache_urls: &cache_urls,
            cache_trust_scope: &cache_trust_scope,
            unsupported_metadata_classes: &unsupported_metadata_classes,
            out_dir: &out_dir,
            json: is_json,
        },
        effect_plan,
    )
}

fn run_validate(
    request: ForeignValidateRequest<'_>,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<(), RunError> {
    assert!(!VALIDATE_COMMAND.is_empty(), "foreign validation command identity must not be empty");
    assert!(!CLI_REPORT_SCHEMA.is_empty(), "foreign import report schema must not be empty");
    let fail_emission = |calls| ForeignReportEmission {
        is_json: request.is_json,
        is_read_ok: false,
        read_calls: calls,
        written: &[],
    };
    let graph = match port.read::<ForeignDerivationGraph>(JsonReadRequest {
        path: request.graph_path,
        artifact: "graph",
        command: VALIDATE_COMMAND,
    })? {
        Ok(graph) => graph,
        Err(report) => return emit_foreign_report(effect_plan, *report, fail_emission(port.read_calls())),
    };
    let index = match read_optional_index(request.index_path, VALIDATE_COMMAND, port)? {
        Ok(index) => index,
        Err(report) => return emit_foreign_report(effect_plan, *report, fail_emission(port.read_calls())),
    };
    let policy = match port.read::<TranslationPolicy>(JsonReadRequest {
        path: request.policy_path,
        artifact: "policy",
        command: VALIDATE_COMMAND,
    })? {
        Ok(policy) => policy,
        Err(report) => return emit_foreign_report(effect_plan, *report, fail_emission(port.read_calls())),
    };
    let receipt = match read_optional_receipt(request.receipt_path, VALIDATE_COMMAND, port)? {
        Ok(receipt) => receipt,
        Err(report) => return emit_foreign_report(effect_plan, *report, fail_emission(port.read_calls())),
    };
    let outcome = validate_inputs(graph, index, policy, receipt);
    emit_foreign_report(effect_plan, outcome, ForeignReportEmission {
        is_json: request.is_json,
        is_read_ok: true,
        read_calls: port.read_calls(),
        written: &[],
    })
}

enum PlanReadOutcome {
    ReadFailed(Box<ForeignImportCliReport>),
    Planned(Box<ForeignImportCliReport>),
}

fn read_and_plan_foreign_inputs(
    request: &ForeignPlanRequest<'_>,
    port: &impl ForeignEffectPort,
) -> Result<PlanReadOutcome, RunError> {
    let graph = match port.read::<ForeignDerivationGraph>(JsonReadRequest {
        path: request.graph_path,
        artifact: "graph",
        command: PLAN_COMMAND,
    })? {
        Ok(graph) => graph,
        Err(report) => return Ok(PlanReadOutcome::ReadFailed(report)),
    };
    let index = match port.read::<PackageIndex>(JsonReadRequest {
        path: request.index_path,
        artifact: "package-index",
        command: PLAN_COMMAND,
    })? {
        Ok(index) => index,
        Err(report) => return Ok(PlanReadOutcome::ReadFailed(report)),
    };
    let policy = match port.read::<TranslationPolicy>(JsonReadRequest {
        path: request.policy_path,
        artifact: "policy",
        command: PLAN_COMMAND,
    })? {
        Ok(policy) => policy,
        Err(report) => return Ok(PlanReadOutcome::ReadFailed(report)),
    };
    let inputs = ForeignPlanInputs {
        graph,
        index,
        package: request.package,
        policy,
        system: request.system,
        realization_route: request.realization_route,
    };
    let outcome = if let Some(path) = request.execution_profile_path {
        let execution_profile = match port.read::<ExecutionProfile>(JsonReadRequest {
            path,
            artifact: "execution-profile",
            command: PLAN_COMMAND,
        })? {
            Ok(profile) => profile,
            Err(report) => return Ok(PlanReadOutcome::ReadFailed(report)),
        };
        plan_inputs_with_profile(inputs, &execution_profile)
    } else {
        plan_inputs(inputs)
    };
    Ok(PlanReadOutcome::Planned(Box::new(outcome)))
}

fn publish_foreign_plan_outputs<'a>(
    request: &ForeignPlanRequest<'a>,
    outcome: &ForeignImportCliReport,
    port: &impl ForeignEffectPort,
) -> Result<Vec<(&'static str, &'a Path)>, RunError> {
    let mut written = Vec::with_capacity(2);
    if !outcome.accepted {
        return Ok(written);
    }
    if let Some(path) = request.plan_out {
        let plan = outcome
            .plan
            .as_ref()
            .ok_or_else(|| RunError::Internal("accepted foreign plan report has no plan".to_string()))?;
        port.publish(path, plan, "foreign executable plan")?;
    }
    if let Some(path) = request.receipt_out {
        let receipt = outcome
            .receipt
            .as_ref()
            .ok_or_else(|| RunError::Internal("accepted foreign plan report has no receipt".to_string()))?;
        port.publish(path, receipt, "foreign import receipt")?;
    }
    if let Some(path) = request.plan_out {
        let plan = outcome
            .plan
            .as_ref()
            .ok_or_else(|| RunError::Internal("accepted foreign plan report has no plan".to_string()))?;
        port.verify_written(path, plan, "executable plan", PLAN_COMMAND)?;
        written.push(("foreign-executable-plan", path));
    }
    if let Some(path) = request.receipt_out {
        let receipt = outcome
            .receipt
            .as_ref()
            .ok_or_else(|| RunError::Internal("accepted foreign plan report has no receipt".to_string()))?;
        port.verify_written(path, receipt, "import receipt", PLAN_COMMAND)?;
        written.push(("foreign-import-receipt", path));
    }
    Ok(written)
}

fn run_plan(
    request: ForeignPlanRequest<'_>,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<(), RunError> {
    assert!(!PLAN_COMMAND.is_empty(), "foreign plan command identity must not be empty");
    assert!(!CLI_REPORT_SCHEMA.is_empty(), "foreign plan report schema must not be empty");
    let outcome = match read_and_plan_foreign_inputs(&request, port)? {
        PlanReadOutcome::ReadFailed(report) => {
            return emit_foreign_report(effect_plan, *report, ForeignReportEmission {
                is_json: request.json,
                is_read_ok: false,
                read_calls: port.read_calls(),
                written: &[],
            });
        }
        PlanReadOutcome::Planned(outcome) => *outcome,
    };
    if request.plan_out.is_some() && request.plan_out == request.receipt_out {
        return Err(RunError::Internal("foreign plan and import receipt output paths must differ".to_string()));
    }
    let written = publish_foreign_plan_outputs(&request, &outcome, port)?;
    emit_foreign_report(effect_plan, outcome, ForeignReportEmission {
        is_json: request.json,
        is_read_ok: true,
        read_calls: port.read_calls(),
        written: &written,
    })
}

#[derive(Debug, Serialize)]
struct NarioSourcePreparationEvidence {
    schema: &'static str,
    producer_revision: &'static str,
    format_version: u32,
    supported_direction: &'static str,
    plan_identity_blake3: String,
    translation_policy_blake3: String,
    source_bundle_blake3: String,
    nario_trust_unsigned: bool,
    trusted_public_key_names: Vec<String>,
    archives: Vec<NarioSourceArchiveEvidence>,
    projections: Vec<NarioSourceProjectionEvidence>,
    non_claim: &'static str,
}

#[derive(Debug, Serialize)]
struct NarioSourceArchiveEvidence {
    archive_path: String,
    archive_blake3: String,
    original_paths: Vec<crunch_store::NarioV2ListedPath>,
}

#[derive(Debug, Serialize)]
struct NarioSourceProjectionEvidence {
    payload_id: String,
    requirement_identity_blake3: String,
    original_path: String,
    target_path: String,
    target_source_identity: String,
    target_content_blake3: String,
}

struct ForeignPrepareSourcesRequest<'a> {
    plan_path: &'a Path,
    source_specs: &'a [String],
    nario_paths: &'a [PathBuf],
    is_nario_trust_unsigned: bool,
    nario_trusted_public_keys: &'a [String],
    nario_evidence_out: Option<&'a Path>,
    output_path: &'a Path,
    backend: crunch_store::StoreBackend,
    is_json: bool,
}

struct PreparedSourceInputs {
    bindings: Vec<ForeignSourcePathBinding>,
    nario_evidence: Option<(PathBuf, NarioSourcePreparationEvidence)>,
    _nario_staging: Option<tempfile::TempDir>,
}

fn prepare_source_bindings_and_nario(
    plan: &ForeignExecutablePlan,
    request: &ForeignPrepareSourcesRequest<'_>,
    port: &impl ForeignEffectPort,
) -> Result<PreparedSourceInputs, RunError> {
    let mut bindings = parse_source_bindings(request.source_specs)?;
    if request.nario_paths.is_empty() {
        if request.nario_evidence_out.is_some()
            || request.is_nario_trust_unsigned
            || !request.nario_trusted_public_keys.is_empty()
        {
            return Err(RunError::Internal("Nario trust or evidence options require --nario-v2".to_string()));
        }
        return Ok(PreparedSourceInputs {
            bindings,
            nario_evidence: None,
            _nario_staging: None,
        });
    }
    let evidence_path = request
        .nario_evidence_out
        .ok_or_else(|| RunError::Internal("--nario-evidence-out is required with --nario-v2".to_string()))?;
    let (staging, mut projected, evidence) = port.prepare_nario(
        plan,
        request.nario_paths,
        request.is_nario_trust_unsigned,
        request.nario_trusted_public_keys,
        request.backend,
    )?;
    bindings.append(&mut projected);
    Ok(PreparedSourceInputs {
        bindings,
        nario_evidence: Some((evidence_path.to_path_buf(), evidence)),
        _nario_staging: Some(staging),
    })
}

fn finalize_nario_evidence(
    nario_evidence: &mut Option<(PathBuf, NarioSourcePreparationEvidence)>,
    manifest: &SourceBundleManifest,
    port: &impl ForeignEffectPort,
) -> Result<(), RunError> {
    let Some((evidence_path, evidence)) = nario_evidence.as_mut() else {
        return Ok(());
    };
    evidence.source_bundle_blake3 = manifest.manifest_blake3.clone();
    for projection in &mut evidence.projections {
        let record =
            manifest.records.iter().find(|record| record.identity == projection.payload_id).ok_or_else(|| {
                RunError::Internal(format!(
                    "Nario projection has no target source record for {}",
                    projection.payload_id
                ))
            })?;
        projection.target_source_identity = record.identity.clone();
        projection.target_content_blake3 = record.content_blake3.clone();
    }
    port.publish_nario(evidence_path, evidence)
}

fn print_prepared_source_bundle(
    manifest: &SourceBundleManifest,
    output_path: &Path,
    is_json: bool,
) -> Result<(), RunError> {
    if is_json {
        println!(
            "{}",
            serde_json::to_string(manifest)
                .map_err(|error| RunError::Internal(format!("serializing foreign source bundle: {error}")))?
        );
    } else {
        println!(
            "manifest_blake3={} records={} path={}",
            manifest.manifest_blake3,
            manifest.records.len(),
            output_path.display()
        );
    }
    Ok(())
}

fn run_prepare_sources(
    request: ForeignPrepareSourcesRequest<'_>,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<(), RunError> {
    let plan = match port.read::<ForeignExecutablePlan>(JsonReadRequest {
        path: request.plan_path,
        artifact: "plan",
        command: PREPARE_SOURCES_COMMAND,
    })? {
        Ok(plan) => plan,
        Err(report) => {
            return emit_foreign_report(effect_plan, *report, ForeignReportEmission {
                is_json: request.is_json,
                is_read_ok: false,
                read_calls: port.read_calls(),
                written: &[],
            });
        }
    };
    crate::foreign_executable_plan::validate_foreign_executable_plan(&plan)
        .map_err(|diagnostic| RunError::Internal(format!("foreign source plan is invalid: {}", diagnostic.class)))?;
    let mut prepared = prepare_source_bindings_and_nario(&plan, &request, port)?;
    let is_cache_hydrated_plan =
        is_cache_only_foreign_plan(&plan) || crate::foreign_realization::is_cache_inputs_build_route_plan(&plan);
    let manifest = if is_cache_hydrated_plan {
        if !prepared.bindings.is_empty() {
            return Err(RunError::Internal(
                "cache-only foreign source preparation rejects builder source bindings".to_string(),
            ));
        }
        plan_empty_source_bundle(&plan.target_store_prefix)?
    } else {
        port.plan_source_bundle(&plan.source_requirements, &prepared.bindings, &plan.target_store_prefix)?
    };
    let imported_archive_count = prepared.nario_evidence.as_ref().map_or(0, |(_, evidence)| evidence.archives.len());
    finalize_nario_evidence(&mut prepared.nario_evidence, &manifest, port)?;
    port.publish(request.output_path, &manifest, "foreign source bundle")?;
    if let Some((evidence_path, evidence)) = prepared.nario_evidence.as_ref() {
        port.verify_nario(evidence_path, evidence)?;
    }
    port.verify_written(request.output_path, &manifest, "source bundle", PREPARE_SOURCES_COMMAND)?;
    let mut written = Vec::with_capacity(2);
    if let Some(path) = request.nario_evidence_out {
        written.push(("foreign-nario-evidence", path));
    }
    written.push(("foreign-source-bundle", request.output_path));
    foreign_finish_effects(effect_plan, ForeignEffectsSummary {
        is_read_ok: true,
        read_calls: port.read_calls(),
        store_ok: (!request.nario_paths.is_empty())
            .then_some((None, imported_archive_count == request.nario_paths.len())),
        written: &written,
        is_rejected: false,
    })?;
    print_prepared_source_bundle(&manifest, request.output_path, request.is_json)
}

fn parse_source_bindings(source_specs: &[String]) -> Result<Vec<ForeignSourcePathBinding>, RunError> {
    let mut bindings = Vec::with_capacity(source_specs.len());
    for source_spec in source_specs {
        let (payload_id, path) = source_spec.split_once(SOURCE_BINDING_SEPARATOR).ok_or_else(|| {
            RunError::Internal(format!("foreign source binding must use payload-id=/path syntax: {source_spec}"))
        })?;
        if payload_id.is_empty() || path.is_empty() {
            return Err(RunError::Internal(format!(
                "foreign source binding has an empty payload ID or path: {source_spec}"
            )));
        }
        bindings.push(ForeignSourcePathBinding {
            payload_id: payload_id.to_string(),
            path: PathBuf::from(path),
        });
    }
    Ok(bindings)
}

struct NarioSourceStaging {
    root: tempfile::TempDir,
    output_dir: PathBuf,
    runtime: tokio::runtime::Runtime,
    store: crunch_store::StoreHandle,
}

fn prepare_nario_sources(
    plan: &ForeignExecutablePlan,
    nario_paths: &[PathBuf],
    trust_unsigned: bool,
    trusted_public_keys: &[String],
    backend: crunch_store::StoreBackend,
) -> Result<(tempfile::TempDir, Vec<ForeignSourcePathBinding>, NarioSourcePreparationEvidence), RunError> {
    validate_nario_source_request(plan, nario_paths, trusted_public_keys)?;
    let keys = trusted_public_keys
        .iter()
        .map(|value| {
            nix_compat::narinfo::VerifyingKey::parse(value)
                .map_err(|error| RunError::Internal(format!("invalid Nario trusted public key: {error}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let staging = open_nario_source_staging(backend)?;
    let archives = import_nario_source_archives(&staging, nario_paths, trust_unsigned, &keys)?;
    let (bindings, projections) = project_nario_source_records(plan, &staging.output_dir, &archives)?;
    let trusted_public_key_names = keys.iter().map(|key| key.name().to_string()).collect();
    let evidence = NarioSourcePreparationEvidence {
        schema: NARIO_SOURCE_PREPARATION_SCHEMA,
        producer_revision: crunch_store::NARIO_V2_PRODUCER_REVISION,
        format_version: crunch_store::NARIO_V2_FORMAT_VERSION,
        supported_direction: crunch_store::NARIO_V2_DIRECTION,
        plan_identity_blake3: plan.plan_identity.value.clone(),
        translation_policy_blake3: plan.accepted_import.translation_policy_digest_blake3.clone(),
        source_bundle_blake3: String::new(),
        nario_trust_unsigned: trust_unsigned,
        trusted_public_key_names,
        archives,
        projections,
        non_claim: crunch_store::NARIO_V2_NON_CLAIM,
    };
    Ok((staging.root, bindings, evidence))
}

fn validate_nario_source_request(
    plan: &ForeignExecutablePlan,
    nario_paths: &[PathBuf],
    trusted_public_keys: &[String],
) -> Result<(), RunError> {
    if nario_paths.is_empty() || nario_paths.len() > NARIO_SOURCE_ARCHIVE_COUNT_MAX {
        return Err(RunError::Internal(format!(
            "Nario source archive count must be between 1 and {NARIO_SOURCE_ARCHIVE_COUNT_MAX}"
        )));
    }
    if trusted_public_keys.len() > crunch_store::NARIO_V2_TRUSTED_KEYS_MAX {
        return Err(RunError::Internal(format!(
            "Nario trusted public key count exceeds {}",
            crunch_store::NARIO_V2_TRUSTED_KEYS_MAX
        )));
    }
    if is_cache_only_foreign_plan(plan) || crate::foreign_realization::is_cache_inputs_build_route_plan(plan) {
        return Err(RunError::Internal("cache-hydrated plans reject Nario source projection".to_string()));
    }
    Ok(())
}

fn open_nario_source_staging(backend: crunch_store::StoreBackend) -> Result<NarioSourceStaging, RunError> {
    let root = tempfile::tempdir().map_err(|error| RunError::Internal(format!("creating Nario staging: {error}")))?;
    let output_dir = root.path().join("store");
    let state_dir = root.path().join("state");
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| RunError::Internal(format!("creating Nario source runtime: {error}")))?;
    let store = runtime
        .block_on(crunch_store::StoreHandle::open(crunch_store::StoreConfig {
            backend,
            state_dir,
            output_dir: output_dir.clone(),
            remote_cache_urls: Vec::new(),
            base_state_dirs: Vec::new(),
            source_admission: None,
            fallback_mode: crunch_store::StoreFallbackMode::Strict,
            store_dir: crunch_store::NARIO_V2_STORE_PREFIX.to_string(),
        }))
        .map_err(|error| RunError::Internal(format!("opening Nario source staging store: {error}")))?;
    Ok(NarioSourceStaging {
        root,
        output_dir,
        runtime,
        store,
    })
}

fn import_nario_source_archives(
    staging: &NarioSourceStaging,
    nario_paths: &[PathBuf],
    trust_unsigned: bool,
    trusted_public_keys: &[nix_compat::narinfo::VerifyingKey],
) -> Result<Vec<NarioSourceArchiveEvidence>, RunError> {
    let options = crunch_store::NarioV2ImportOptions {
        trust_unsigned,
        trusted_public_keys: trusted_public_keys.to_vec(),
        materialize: true,
    };
    let mut archives = Vec::with_capacity(nario_paths.len());
    for archive_path in nario_paths {
        let file = std::fs::File::open(archive_path)
            .map_err(|error| RunError::Internal(format!("opening Nario source {}: {error}", archive_path.display())))?;
        let mut reader = tokio::io::BufReader::new(tokio::fs::File::from_std(file));
        let report = staging
            .runtime
            .block_on(crunch_store::import_nario_v2(&staging.store, &mut reader, &options))
            .map_err(|error| {
                RunError::Internal(format!("importing Nario source {}: {error}", archive_path.display()))
            })?;
        archives.push(NarioSourceArchiveEvidence {
            archive_path: archive_path.display().to_string(),
            archive_blake3: report.archive_blake3,
            original_paths: report.paths,
        });
    }
    Ok(archives)
}

fn project_nario_source_records(
    plan: &ForeignExecutablePlan,
    output_dir: &Path,
    archives: &[NarioSourceArchiveEvidence],
) -> Result<(Vec<ForeignSourcePathBinding>, Vec<NarioSourceProjectionEvidence>), RunError> {
    let requirements = plan
        .source_requirements
        .iter()
        .map(|requirement| (requirement.foreign_path.as_str(), requirement))
        .collect::<BTreeMap<_, _>>();
    let max_records = plan.source_requirements.len().min(MAX_SOURCE_PAYLOADS);
    let mut matched_payloads = BTreeSet::new();
    let mut bindings = Vec::with_capacity(max_records);
    let mut projections = Vec::with_capacity(max_records);
    for original in archives.iter().flat_map(|archive| &archive.original_paths) {
        if bindings.len() >= MAX_SOURCE_PAYLOADS || projections.len() >= MAX_SOURCE_PAYLOADS {
            return Err(RunError::Internal(format!("Nario source projections exceed limit of {MAX_SOURCE_PAYLOADS}")));
        }
        let requirement = requirements.get(original.store_path.as_str()).ok_or_else(|| {
            RunError::Internal(format!(
                "Nario record {} is not an exact non-derivation source requirement",
                original.store_path
            ))
        })?;
        if !matched_payloads.insert(requirement.payload_id.clone()) {
            return Err(RunError::Internal(format!(
                "ambiguous Nario records match source requirement {}",
                requirement.payload_id
            )));
        }
        let short = original.store_path.strip_prefix("/nix/store/").ok_or_else(|| {
            RunError::Internal(format!("Nario source path has the wrong prefix: {}", original.store_path))
        })?;
        bindings.push(ForeignSourcePathBinding {
            payload_id: requirement.payload_id.clone(),
            path: output_dir.join(short),
        });
        projections.push(NarioSourceProjectionEvidence {
            payload_id: requirement.payload_id.clone(),
            requirement_identity_blake3: requirement.descriptor_digest.clone(),
            original_path: original.store_path.clone(),
            target_path: requirement.target_path.clone(),
            target_source_identity: String::new(),
            target_content_blake3: String::new(),
        });
    }
    Ok((bindings, projections))
}

struct LoadedAuditInputs {
    plan: ForeignExecutablePlan,
    realization_receipt: crate::foreign_realization_receipt::ForeignRealizationReceipt,
    policy: crunch_store::ForeignProvenancePolicy,
}

fn load_audit_inputs(
    request: &ForeignAuditCommandRequest<'_>,
    is_json: bool,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<LoadedAuditInputs, RunError> {
    let plan = read_required_foreign_json::<ForeignExecutablePlan>(
        JsonReadRequest {
            path: request.plan_path,
            artifact: "plan",
            command: AUDIT_COMMAND,
        },
        is_json,
        effect_plan,
        port,
    )?;
    let realization_receipt =
        read_required_foreign_json::<crate::foreign_realization_receipt::ForeignRealizationReceipt>(
            JsonReadRequest {
                path: request.realization_receipt_path,
                artifact: "realization-receipt",
                command: AUDIT_COMMAND,
            },
            is_json,
            effect_plan,
            port,
        )?;
    let policy = read_required_foreign_json::<crunch_store::ForeignProvenancePolicy>(
        JsonReadRequest {
            path: request.policy_path,
            artifact: "provenance-policy",
            command: AUDIT_COMMAND,
        },
        is_json,
        effect_plan,
        port,
    )?;
    Ok(LoadedAuditInputs {
        plan,
        realization_receipt,
        policy,
    })
}

fn emit_audit_receipt(
    receipt: &ForeignProvenanceAuditReceipt,
    output_path: &Path,
    is_json: bool,
) -> Result<(), RunError> {
    if is_json {
        println!(
            "{}",
            serde_json::to_string(receipt).map_err(|error| RunError::Internal(format!(
                "serializing foreign provenance audit receipt: {error}"
            )))?
        );
    } else {
        println!(
            "status={} strongest_state={} audit_blake3={} roots={} closure_paths={} findings={} path={}",
            receipt.status,
            receipt.strongest_state,
            receipt.audit_blake3,
            receipt.selected_root_node_ids.len(),
            receipt.closure_paths.len(),
            receipt.findings.len(),
            output_path.display()
        );
    }
    if receipt.status == "pass" {
        Ok(())
    } else {
        Err(RunError::Reported(FAILURE_EXIT_CODE))
    }
}

fn run_audit(
    request: ForeignAuditCommandRequest<'_>,
    context: &ForeignImportContext<'_>,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<(), RunError> {
    assert!(!AUDIT_COMMAND.is_empty(), "foreign audit command identity must not be empty");
    if port.output_exists(request.output_path)? {
        return Err(RunError::Internal(format!(
            "foreign provenance audit output already exists: {}",
            request.output_path.display()
        )));
    }
    let inputs = load_audit_inputs(&request, context.json, effect_plan, port)?;
    let (keypair, _key_path) = port.load_existing_key(request.signing_key_path, context.state_dir)?;
    let cache_keys = trusted_cache_keys_from_plan(&inputs.plan)?;
    let trusted_keys = crunch_build::build_trusted_keys(&keypair, Some(&cache_keys));
    let receipt: ForeignProvenanceAuditReceipt = port.audit(ForeignProvenanceAuditRequest {
        plan: &inputs.plan,
        realization_receipt: &inputs.realization_receipt,
        policy: &inputs.policy,
        selected_root_node_ids: request.selected_roots,
        output_dir: context.output_dir,
        state_dir: context.state_dir,
        backend: context.backend,
        base_state_dirs: context.base_state_dirs,
        source_admission: context.source_admission,
        trusted_keys: &trusted_keys,
    })?;
    port.publish(request.output_path, &receipt, "foreign provenance audit receipt")?;
    port.verify_written(request.output_path, &receipt, "provenance audit receipt", AUDIT_COMMAND)?;
    foreign_finish_effects(effect_plan, ForeignEffectsSummary {
        is_read_ok: true,
        read_calls: port.read_calls(),
        store_ok: Some((Some(context.state_dir), receipt.status == "pass")),
        written: &[("foreign-audit-receipt", request.output_path)],
        is_rejected: receipt.status != "pass",
    })?;
    emit_audit_receipt(&receipt, request.output_path, context.json)
}

// Compile-time: the build core bound is positive and well formed.
const _: () = assert!(FOREIGN_BUILD_CORES_MIN > 0);
const _: () = assert!(FOREIGN_BUILD_CORES_MAX >= FOREIGN_BUILD_CORES_MIN);

/// A caller-chosen core count is only meaningful on the route whose receipt records it.
fn validate_foreign_build_cores(build_cores: u32, plan: &ForeignExecutablePlan) -> Result<(), RunError> {
    if !(FOREIGN_BUILD_CORES_MIN..=FOREIGN_BUILD_CORES_MAX).contains(&build_cores) {
        return Err(RunError::Internal(format!(
            "foreign realization build cores {build_cores} are outside \
             {FOREIGN_BUILD_CORES_MIN}..={FOREIGN_BUILD_CORES_MAX}"
        )));
    }
    if build_cores != DEFAULT_FOREIGN_BUILD_CORES
        && plan.realization_route.as_deref() != Some(crate::foreign_executable_plan::CACHE_INPUTS_BUILD_OR_REUSE_ROUTE)
    {
        let route = plan.realization_route.as_deref().unwrap_or("ordinary");
        return Err(RunError::Internal(format!(
            "foreign realization route {route} has no field for --build-cores {build_cores}; \
             a non-default core count requires route {}",
            crate::foreign_executable_plan::CACHE_INPUTS_BUILD_OR_REUSE_ROUTE
        )));
    }
    Ok(())
}

struct RealizeLoadedInputs {
    plan: ForeignExecutablePlan,
    import_receipt: ImportReceipt,
    source_bundle: SourceBundleManifest,
    cache_closure_policy: Option<ForeignCacheClosurePolicy>,
    execution_profiles: BTreeMap<String, ExecutionProfile>,
}

struct RealizeTrustedKeys {
    cache_keys: Vec<nix_compat::narinfo::VerifyingKey>,
    trusted_keys: Vec<nix_compat::narinfo::VerifyingKey>,
    trusted_builder_public_keys: Vec<nix_compat::narinfo::VerifyingKey>,
}

fn load_realize_inputs(
    request: &ForeignRealizeCommandRequest<'_>,
    context: &ForeignImportContext<'_>,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<RealizeLoadedInputs, RunError> {
    let plan = read_required_realization_json::<ForeignExecutablePlan>(
        request.plan_path,
        "plan",
        context.json,
        effect_plan,
        port,
    )?;
    let import_receipt = read_required_realization_json::<ImportReceipt>(
        request.import_receipt_path,
        "import-receipt",
        context.json,
        effect_plan,
        port,
    )?;
    let source_bundle = read_required_foreign_json_with_limit::<SourceBundleManifest>(
        ForeignRequiredJsonRead {
            path: request.source_bundle_path,
            artifact: "source-bundle",
            command: REALIZE_COMMAND,
            is_json: context.json,
            max_bytes: context.source_bundle_bytes_max,
        },
        effect_plan,
        port,
    )?;
    let cache_closure_policy = request
        .cache_closure_policy_path
        .map(|path| {
            read_required_realization_json::<ForeignCacheClosurePolicy>(
                path,
                "cache-closure-policy",
                context.json,
                effect_plan,
                port,
            )
        })
        .transpose()?;
    let mut execution_profiles = BTreeMap::new();
    for profile_path in request.execution_profile_paths {
        let profile = read_required_realization_json::<ExecutionProfile>(
            profile_path,
            "execution-profile",
            context.json,
            effect_plan,
            port,
        )?;
        if execution_profiles.insert(profile.profile_id.clone(), profile).is_some() {
            return Err(RunError::Internal("foreign realization repeats an execution profile ID".to_string()));
        }
    }
    Ok(RealizeLoadedInputs {
        plan,
        import_receipt,
        source_bundle,
        cache_closure_policy,
        execution_profiles,
    })
}

fn validate_realize_request_and_admission(
    request: &ForeignRealizeCommandRequest<'_>,
    inputs: &RealizeLoadedInputs,
) -> Result<Vec<String>, RunError> {
    let mut selected_roots = if request.selected_roots.is_empty() {
        inputs.plan.selected_roots.iter().map(|root| root.node_id.clone()).collect::<Vec<_>>()
    } else {
        request.selected_roots.to_vec()
    };
    let selected_root_count = selected_roots.len();
    selected_roots.sort();
    selected_roots.dedup();
    if selected_roots.len() != selected_root_count {
        return Err(RunError::Internal("foreign realization selected-root set contains a duplicate".to_string()));
    }
    if request.substitute && request.no_substitute {
        return Err(RunError::Internal(
            "foreign realization cannot enable and disable substitution together".to_string(),
        ));
    }
    if request.offline && request.substitute {
        return Err(RunError::Internal("offline foreign realization cannot enable cache substitution".to_string()));
    }
    let is_cache_only = is_cache_only_foreign_plan(&inputs.plan);
    let is_cache_inputs_build_roots = crate::foreign_realization::is_cache_inputs_build_roots_plan(&inputs.plan);
    let is_cache_inputs_build_or_reuse = crate::foreign_realization::is_cache_inputs_build_or_reuse_plan(&inputs.plan);
    validate_foreign_build_cores(request.build_cores, &inputs.plan)?;
    let is_cache_hydrated = is_cache_only || is_cache_inputs_build_roots || is_cache_inputs_build_or_reuse;
    if is_cache_hydrated && (!request.substitute || request.offline) {
        return Err(RunError::Internal("cache-hydrated foreign realization requires online substitution".to_string()));
    }
    if is_cache_hydrated && inputs.cache_closure_policy.is_none() {
        return Err(RunError::Internal(
            "cache-hydrated foreign realization requires --cache-closure-policy".to_string(),
        ));
    }
    if !is_cache_hydrated && inputs.cache_closure_policy.is_some() {
        return Err(RunError::Internal(
            "cache closure policy is only valid for a cache-hydrated foreign plan".to_string(),
        ));
    }
    validate_foreign_realization_admission(ForeignRealizationAdmission {
        plan: &inputs.plan,
        import_receipt: &inputs.import_receipt,
        selected_root_node_ids: &selected_roots,
        execution_profiles: &inputs.execution_profiles,
        remote_execution_requested: request.remote,
    })
    .map_err(|error| RunError::Internal(error.to_string()))?;
    if let Some(policy) = inputs.cache_closure_policy.as_ref() {
        validate_foreign_cache_closure_policy(policy).map_err(|error| RunError::Internal(error.to_string()))?;
        validate_cache_only_source_bundle(&inputs.source_bundle, request.source_bundle_blake3)
            .map_err(|error| RunError::Internal(error.to_string()))?;
    } else {
        validate_foreign_source_admission(ForeignSourceAdmission {
            source_requirements: &inputs.plan.source_requirements,
            source_bundle: &inputs.source_bundle,
            expected_manifest_blake3: request.source_bundle_blake3,
        })
        .map_err(|error| RunError::Internal(error.to_string()))?;
    }
    Ok(selected_roots)
}

fn resolve_realize_trusted_keys(
    raw_builder_keys: &[String],
    plan: &ForeignExecutablePlan,
    keypair: &crunch_build::signing::KeyPair,
) -> Result<RealizeTrustedKeys, RunError> {
    let cache_keys = trusted_cache_keys_from_plan(plan)?;
    let mut trusted_keys = crunch_build::build_trusted_keys(keypair, Some(&cache_keys));
    let mut trusted_builder_public_keys = Vec::with_capacity(raw_builder_keys.len());
    for raw in raw_builder_keys {
        let key = nix_compat::narinfo::VerifyingKey::parse(raw)
            .map_err(|error| RunError::Internal(format!("parsing --trusted-builder-public-key {raw}: {error}")))?;
        if !trusted_keys.iter().any(|existing| existing.public_key_bytes() == key.public_key_bytes()) {
            trusted_keys.push(key.clone());
        }
        if !trusted_builder_public_keys
            .iter()
            .any(|existing: &nix_compat::narinfo::VerifyingKey| existing.public_key_bytes() == key.public_key_bytes())
        {
            trusted_builder_public_keys.push(key);
        }
    }
    Ok(RealizeTrustedKeys {
        cache_keys,
        trusted_keys,
        trusted_builder_public_keys,
    })
}

fn publish_realize_receipt_and_effects(
    receipt_out: &Path,
    context: &ForeignImportContext<'_>,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
    outcome: &crate::foreign_realization_shell::ForeignRealizationOutcome,
) -> Result<bool, RunError> {
    let receipt = &outcome.receipt;
    if context.json {
        // stdout carries the receipt itself, so each failure is one JSON line on stderr.
        for failure in &outcome.diagnostic_persistence_failures {
            eprintln!("{}", serde_json::json!({ "diagnostic_persistence_failure": failure }));
        }
    } else {
        crate::build_cmd::print_diagnostic_persistence_failures(&outcome.diagnostic_persistence_failures);
    }
    port.publish(receipt_out, receipt, "foreign realization receipt")?;
    for (path, bytes) in &outcome.built_root_index {
        publish_built_root_index(path, bytes)?;
    }
    port.verify_written(receipt_out, receipt, "realization receipt", REALIZE_COMMAND)?;
    let locks_dir = crate::foreign_realization_shell::root_lock_dir(context.state_dir);
    let index_dir = crate::foreign_realization_shell::built_root_index_dir(context.state_dir);
    let declares = |id: &str| effect_plan.effects.iter().any(|effect| effect.effect_id.0 == id);
    let mut written = vec![("foreign-realization-receipt", receipt_out)];
    if declares(REALIZATION_LOCKS_EFFECT) {
        // Locks are acquired before the store opens; the directory exists on every v2 run.
        fs::create_dir_all(&locks_dir)
            .map_err(|error| RunError::Internal(format!("creating {}: {error}", locks_dir.display())))?;
        written.push((REALIZATION_LOCKS_EFFECT, locks_dir.as_path()));
    }
    if declares(REALIZATION_BUILT_ROOT_INDEX_EFFECT) {
        // A reuse-only run writes no entry but still ensures the index directory exists.
        fs::create_dir_all(&index_dir)
            .map_err(|error| RunError::Internal(format!("creating {}: {error}", index_dir.display())))?;
        written.push((REALIZATION_BUILT_ROOT_INDEX_EFFECT, index_dir.as_path()));
    }
    let is_failed = receipt.failure().is_some();
    foreign_finish_effects(effect_plan, ForeignEffectsSummary {
        is_read_ok: true,
        read_calls: port.read_calls(),
        store_ok: Some((
            Some(context.state_dir),
            !is_failed && receipt.status() == crate::foreign_realization_receipt::FOREIGN_REALIZATION_COMPLETE_STATUS,
        )),
        written: &written,
        is_rejected: is_failed,
    })?;
    Ok(is_failed)
}

fn emit_realize_receipt(
    receipt: &crate::foreign_realization_receipt::ForeignRealizationReceiptAny,
    receipt_out: &Path,
    is_json: bool,
) -> Result<(), RunError> {
    if is_json {
        println!(
            "{}",
            serde_json::to_string(receipt)
                .map_err(|error| RunError::Internal(format!("serializing foreign realization receipt: {error}")))?
        );
    } else {
        println!(
            "status={} receipt_blake3={} roots={} units={} sources={} path={}",
            receipt.status(),
            receipt.receipt_blake3(),
            receipt.selected_root_node_ids().len(),
            receipt.units().len(),
            receipt.sources().len(),
            receipt_out.display()
        );
    }
    Ok(())
}

fn run_realize(
    request: ForeignRealizeCommandRequest<'_>,
    context: &ForeignImportContext<'_>,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
    on_realize: impl FnOnce(&crate::foreign_realization_receipt::ForeignRealizationReceiptAny) -> Result<(), RunError>,
) -> Result<(), RunError> {
    assert!(!REALIZE_COMMAND.is_empty(), "foreign realize command identity must not be empty");
    if port.output_exists(request.receipt_out)? {
        return Err(RunError::Internal(format!(
            "foreign realization receipt output already exists: {}",
            request.receipt_out.display()
        )));
    }
    let inputs = load_realize_inputs(&request, context, effect_plan, port)?;
    let selected_roots = validate_realize_request_and_admission(&request, &inputs)?;
    port.preflight_store(
        context.backend,
        context.state_dir,
        &inputs.plan.target_store_prefix,
        context.base_state_dirs,
        context.source_admission.map(std::sync::Arc::as_ref),
    )?;
    let keypair = port.load_or_generate_key(request.signing_key_path, context.state_dir, !context.json)?;
    let keys = resolve_realize_trusted_keys(request.trusted_builder_public_keys, &inputs.plan, &keypair)?;
    let outcome = port.realize(ForeignRealizationRequest {
        plan: &inputs.plan,
        import_receipt: &inputs.import_receipt,
        source_bundle: &inputs.source_bundle,
        expected_source_bundle_blake3: request.source_bundle_blake3,
        selected_root_node_ids: &selected_roots,
        execution_profiles: &inputs.execution_profiles,
        cache_closure_policy: inputs.cache_closure_policy.as_ref(),
        output_dir: context.output_dir,
        state_dir: context.state_dir,
        backend: context.backend,
        base_state_dirs: context.base_state_dirs,
        source_admission: context.source_admission,
        keypair: &keypair,
        trusted_keys: &keys.trusted_keys,
        max_jobs: crunch_pipeline::resolve_max_jobs(request.jobs),
        substitution_enabled: request.substitute,
        offline: request.offline,
        remote_execution_requested: request.remote,
        verbose: context.verbose,
        cache_keys: &keys.cache_keys,
        trusted_builder_public_keys: &keys.trusted_builder_public_keys,
        build_cores: request.build_cores,
    })?;
    let is_failed = publish_realize_receipt_and_effects(request.receipt_out, context, effect_plan, port, &outcome)?;
    on_realize(&outcome.receipt)?;
    emit_realize_receipt(&outcome.receipt, request.receipt_out, context.json)?;
    drop(outcome);
    if is_failed {
        Err(RunError::Reported(FAILURE_EXIT_CODE))
    } else {
        Ok(())
    }
}

/// Publish one built-root index entry without replacing different bytes.
fn publish_built_root_index(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    use std::io::Write as _;

    assert!(!bytes.is_empty(), "built-root index bytes must not be empty");
    match std::fs::read(path) {
        Ok(existing) => {
            if existing == bytes {
                return Ok(());
            }
            return Err(RunError::Internal(format!(
                "built-root index already holds different bytes: {}",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(RunError::Internal(format!("reading built-root index {}: {error}", path.display())));
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| RunError::Internal(format!("creating {}: {error}", parent.display())))?;
    }
    let mut file = match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = std::fs::read(path)
                .map_err(|error| RunError::Internal(format!("reading built-root index {}: {error}", path.display())))?;
            if existing == bytes {
                return Ok(());
            }
            return Err(RunError::Internal(format!(
                "built-root index already holds different bytes: {}",
                path.display()
            )));
        }
        Err(error) => {
            return Err(RunError::Internal(format!("creating built-root index {}: {error}", path.display())));
        }
    };
    file.write_all(bytes)
        .map_err(|error| RunError::Internal(format!("writing built-root index {}: {error}", path.display())))?;
    file.sync_data()
        .map_err(|error| RunError::Internal(format!("syncing built-root index {}: {error}", path.display())))
}

fn trusted_cache_keys_from_plan(
    plan: &ForeignExecutablePlan,
) -> Result<Vec<nix_compat::narinfo::VerifyingKey>, RunError> {
    let cache_urls = plan
        .substitution_audit
        .iter()
        .map(|audit| audit.cache_url.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let mut keys_by_encoding = std::collections::BTreeMap::new();
    for cache_url in cache_urls {
        let keys = crunch_store::parse_remote_trusted_public_keys(cache_url).map_err(|error| {
            RunError::Internal(format!("foreign plan cache trust configuration is invalid: {error}"))
        })?;
        for key in keys {
            keys_by_encoding.entry(key.to_string()).or_insert(key);
        }
    }
    if (is_cache_only_foreign_plan(plan) || crate::foreign_realization::is_cache_inputs_build_route_plan(plan))
        && keys_by_encoding.is_empty()
    {
        return Err(RunError::Internal(
            "cache-only foreign plan has no receipt-bound trusted cache public key".to_string(),
        ));
    }
    Ok(keys_by_encoding.into_values().collect())
}

struct ForeignRequiredJsonRead<'a> {
    path: &'a Path,
    artifact: &'a str,
    command: &'a str,
    is_json: bool,
    max_bytes: u64,
}

fn read_required_realization_json<T: DeserializeOwned>(
    path: &Path,
    artifact: &str,
    is_json: bool,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<T, RunError> {
    read_required_foreign_json(
        JsonReadRequest {
            path,
            artifact,
            command: REALIZE_COMMAND,
        },
        is_json,
        effect_plan,
        port,
    )
}

fn read_required_foreign_json<T: DeserializeOwned>(
    request: JsonReadRequest<'_>,
    is_json: bool,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<T, RunError> {
    read_required_foreign_json_with_limit(
        ForeignRequiredJsonRead {
            path: request.path,
            artifact: request.artifact,
            command: request.command,
            is_json,
            max_bytes: DEFAULT_FOREIGN_JSON_ARTIFACT_BYTES_MAX,
        },
        effect_plan,
        port,
    )
}

fn read_required_foreign_json_with_limit<T: DeserializeOwned>(
    read: ForeignRequiredJsonRead<'_>,
    effect_plan: &mantle_application_contract::EffectPlan,
    port: &impl ForeignEffectPort,
) -> Result<T, RunError> {
    match port.read_with_limit::<T>(
        JsonReadRequest {
            path: read.path,
            artifact: read.artifact,
            command: read.command,
        },
        read.max_bytes,
    )? {
        Ok(value) => Ok(value),
        Err(report) => match emit_foreign_report(effect_plan, *report, ForeignReportEmission {
            is_json: read.is_json,
            is_read_ok: false,
            read_calls: port.read_calls(),
            written: &[],
        }) {
            Err(error) => Err(error),
            Ok(()) => Err(RunError::Internal(format!(
                "rejected foreign {} input unexpectedly returned success",
                read.command
            ))),
        },
    }
}

fn run_produce_nix(
    request: NixProducerRequest<'_>,
    plan: &mantle_application_contract::EffectPlan,
) -> Result<(), RunError> {
    assert!(!PRODUCE_NIX_COMMAND.is_empty(), "Nix producer command identity must not be empty");
    assert_ne!(NIXPKGS_GRAPH_FILE, NIXPKGS_INDEX_FILE, "Nix producer artifact names must differ");
    let closure = match read_nix_producer_closure(
        request.derivation_json_path,
        request.drv_file_specs,
        request.drv_dir,
        request.root_derivation,
    )? {
        Ok(closure) => closure,
        Err(report) => return emit_producer_report(plan, *report, request.json, false, None),
    };
    let config = NixProducerConfig {
        package_name: request.package.to_string(),
        system: request.system.to_string(),
        root_derivation: request.root_derivation.to_string(),
        producer_identity: request.producer_identity.to_string(),
        producer_revision: request.producer_revision.to_string(),
        cache_hints: request
            .cache_urls
            .iter()
            .map(|cache_url| CacheHint {
                cache_url: cache_url.clone(),
                trust_scope: request.cache_trust_scope.to_string(),
            })
            .collect(),
        unsupported_metadata_classes: request.unsupported_metadata_classes.to_vec(),
    };
    let artifacts = match lower_nix_derivation_json_closure(&closure, &config) {
        Ok(artifacts) => artifacts,
        Err(diagnostic) => {
            return emit_producer_report(
                plan,
                rejected_report(PRODUCE_NIX_COMMAND, diagnostic),
                request.json,
                true,
                None,
            );
        }
    };
    fs::create_dir_all(request.out_dir).map_err(|error| {
        RunError::Internal(format!("creating foreign import artifact directory {}: {error}", request.out_dir.display()))
    })?;
    let graph_path = request.out_dir.join(NIXPKGS_GRAPH_FILE);
    let index_path = request.out_dir.join(NIXPKGS_INDEX_FILE);
    write_json_file(&graph_path, &artifacts.graph)?;
    write_json_file(&index_path, &artifacts.package_index)?;
    let published = ProducerArtifacts {
        out_dir: request.out_dir,
        graph: &graph_path,
        index: &index_path,
    };
    emit_producer_report(
        plan,
        producer_report(PRODUCE_NIX_COMMAND, &graph_path, &index_path),
        request.json,
        true,
        Some(published),
    )
}

fn run_produce_aterm(
    request: AtermProducerRequest<'_>,
    plan: &mantle_application_contract::EffectPlan,
) -> Result<(), RunError> {
    assert!(!PRODUCE_ATERM_COMMAND.is_empty(), "ATerm producer command identity must not be empty");
    assert_ne!(ATERM_GRAPH_FILE, ATERM_INDEX_FILE, "ATerm producer artifact names must differ");
    let inputs = match read_aterm_producer_inputs(request.source_prefix, request.drv_file_specs, request.drv_dir)? {
        Ok(inputs) => inputs,
        Err(report) => return emit_producer_report(plan, *report, request.json, false, None),
    };
    let closure = match parse_prefix_aware_aterm_bundle(request.source_prefix, &inputs) {
        Ok(closure) => closure,
        Err(diagnostic) => {
            return emit_producer_report(
                plan,
                rejected_report(PRODUCE_ATERM_COMMAND, diagnostic),
                request.json,
                true,
                None,
            );
        }
    };
    let config = AtermProducerConfig {
        source_prefix: request.source_prefix.to_string(),
        producer_kind: request.producer_kind.to_string(),
        package_name: request.package.to_string(),
        system: request.system.to_string(),
        root_derivation: request.root_derivation.to_string(),
        producer_identity: request.producer_identity.to_string(),
        producer_revision: request.producer_revision.to_string(),
        cache_hints: producer_cache_hints(request.cache_urls, request.cache_trust_scope),
        unsupported_metadata_classes: request.unsupported_metadata_classes.to_vec(),
    };
    let artifacts = match lower_prefix_aware_aterm_closure(&closure, &config) {
        Ok(artifacts) => artifacts,
        Err(diagnostic) => {
            return emit_producer_report(
                plan,
                rejected_report(PRODUCE_ATERM_COMMAND, diagnostic),
                request.json,
                true,
                None,
            );
        }
    };
    fs::create_dir_all(request.out_dir).map_err(|error| {
        RunError::Internal(format!("creating foreign import artifact directory {}: {error}", request.out_dir.display()))
    })?;
    let graph_path = request.out_dir.join(ATERM_GRAPH_FILE);
    let index_path = request.out_dir.join(ATERM_INDEX_FILE);
    write_json_file(&graph_path, &artifacts.graph)?;
    write_json_file(&index_path, &artifacts.package_index)?;
    let published = ProducerArtifacts {
        out_dir: request.out_dir,
        graph: &graph_path,
        index: &index_path,
    };
    emit_producer_report(
        plan,
        producer_report(PRODUCE_ATERM_COMMAND, &graph_path, &index_path),
        request.json,
        true,
        Some(published),
    )
}

fn backend_contract_request(
    request: &BackendProducerCliRequest<'_>,
) -> Result<BackendContractRequest, Box<ForeignImportCliReport>> {
    debug_assert!(!request.backend.is_empty(), "backend flag is required by clap");
    let kind = ProducerBackendKind::parse(request.backend).ok_or_else(|| {
        Box::new(rejected_report(
            PRODUCE_BACKEND_COMMAND,
            diagnostic("unknown-backend", None, "backend must be one of: fix, host-nix"),
        ))
    })?;
    let attribute = request.attribute.map(ToOwned::to_owned);
    let target = match (request.file, request.expr) {
        (Some(file), None) => ProducerTarget::File {
            path: file.display().to_string(),
            attribute,
        },
        (None, Some(expr)) => ProducerTarget::Expr {
            text: expr.to_string(),
            attribute,
        },
        _ => {
            return Err(Box::new(rejected_report(
                PRODUCE_BACKEND_COMMAND,
                diagnostic("invalid-request", None, "provide exactly one of --file or --expr"),
            )));
        }
    };
    let mut eval_args: BTreeMap<String, String> = BTreeMap::new();
    for raw_arg in request.eval_args {
        let Some((key, value)) = raw_arg.split_once(DRV_SPEC_SEPARATOR) else {
            return Err(Box::new(rejected_report(
                PRODUCE_BACKEND_COMMAND,
                diagnostic("invalid-request", None, "--arg entries must use key=value form"),
            )));
        };
        if eval_args.len() >= MAX_BACKEND_EVAL_ARGS {
            return Err(Box::new(rejected_report(
                PRODUCE_BACKEND_COMMAND,
                diagnostic("invalid-request", None, &format!("--arg entries exceed {MAX_BACKEND_EVAL_ARGS} entries")),
            )));
        }
        eval_args.insert(key.to_string(), value.to_string());
    }
    let defaults = ProducerBudget::default();
    Ok(BackendContractRequest {
        schema: NIX_PRODUCER_CONTRACT_SCHEMA.to_string(),
        backend: kind,
        target,
        eval_args,
        system: request.system.to_string(),
        budget: ProducerBudget {
            wall_time_ms_max: request.wall_time_ms_max.unwrap_or(defaults.wall_time_ms_max),
            memory_bytes_max: request.memory_bytes_max.unwrap_or(defaults.memory_bytes_max),
            output_bytes_max: request.output_bytes_max.unwrap_or(defaults.output_bytes_max),
            drv_file_count_max: request.drv_file_count_max.unwrap_or(defaults.drv_file_count_max),
        },
    })
}

fn lower_backend_closure(
    request: &BackendProducerCliRequest<'_>,
    kind: ProducerBackendKind,
    success: &crate::nix_producer::ProducerSuccess,
) -> Result<Result<(PathBuf, PathBuf), Box<ForeignImportCliReport>>, RunError> {
    let drv_dir = PathBuf::from(&success.drv_dir);
    let inputs = match read_aterm_drv_dir(NIX_LOGICAL_STORE_PREFIX, &drv_dir)? {
        Ok(inputs) => inputs,
        Err(report) => return Ok(Err(report)),
    };
    let closure = match parse_prefix_aware_aterm_bundle(NIX_LOGICAL_STORE_PREFIX, &inputs) {
        Ok(closure) => closure,
        Err(diagnostic) => return Ok(Err(Box::new(rejected_report(PRODUCE_BACKEND_COMMAND, diagnostic)))),
    };
    let config = AtermProducerConfig {
        source_prefix: NIX_LOGICAL_STORE_PREFIX.to_string(),
        producer_kind: kind.as_str().to_string(),
        package_name: request.package.to_string(),
        system: request.system.to_string(),
        root_derivation: success.root_drv_path.clone(),
        producer_identity: success.identity.binary_identity.clone(),
        producer_revision: success.identity.backend_version.clone(),
        cache_hints: Vec::new(),
        unsupported_metadata_classes: Vec::new(),
    };
    let artifacts = match lower_prefix_aware_aterm_closure(&closure, &config) {
        Ok(artifacts) => artifacts,
        Err(diagnostic) => return Ok(Err(Box::new(rejected_report(PRODUCE_BACKEND_COMMAND, diagnostic)))),
    };
    fs::create_dir_all(request.out_dir).map_err(|error| {
        RunError::Internal(format!("creating foreign import artifact directory {}: {error}", request.out_dir.display()))
    })?;
    let graph_path = request.out_dir.join(ATERM_GRAPH_FILE);
    let index_path = request.out_dir.join(ATERM_INDEX_FILE);
    write_json_file(&graph_path, &artifacts.graph)?;
    write_json_file(&index_path, &artifacts.package_index)?;
    Ok(Ok((graph_path, index_path)))
}

fn run_produce_backend(
    request: BackendProducerCliRequest<'_>,
    plan: &mantle_application_contract::EffectPlan,
) -> Result<(), RunError> {
    assert!(!PRODUCE_BACKEND_COMMAND.is_empty(), "backend producer command identity must not be empty");
    assert!(request.backend_binary.is_absolute(), "backend binary path must be absolute");
    let contract_request = match backend_contract_request(&request) {
        Ok(contract_request) => contract_request,
        Err(report) => return emit_producer_report(plan, *report, request.json, false, None),
    };
    let run_config = BackendRunConfig {
        binary_path: request.backend_binary.to_path_buf(),
        version_label: request.backend_version.to_string(),
        store_read_root: PathBuf::from(NIX_LOGICAL_STORE_PREFIX_ROOT),
        work_dir: request.work_dir.to_path_buf(),
    };
    let success = match run_backend(&contract_request, &run_config) {
        Ok(success) => success,
        Err(error) => {
            return emit_producer_report(
                plan,
                rejected_report(PRODUCE_BACKEND_COMMAND, diagnostic(error.class.as_str(), None, &error.detail)),
                request.json,
                false,
                None,
            );
        }
    };
    let (graph_path, index_path) = match lower_backend_closure(&request, contract_request.backend, &success)? {
        Ok(paths) => paths,
        Err(report) => return emit_producer_report(plan, *report, request.json, true, None),
    };
    let published = ProducerArtifacts {
        out_dir: request.out_dir,
        graph: &graph_path,
        index: &index_path,
    };
    emit_producer_report(
        plan,
        producer_report(PRODUCE_BACKEND_COMMAND, &graph_path, &index_path),
        request.json,
        true,
        Some(published),
    )
}

/// The two artifacts one producer publishes into its output directory.
struct ProducerArtifacts<'a> {
    out_dir: &'a Path,
    graph: &'a Path,
    index: &'a Path,
}

impl ProducerArtifacts<'_> {
    /// A published artifact is observed, not assumed: both files must read back as non-empty
    /// regular files.
    fn reads_back(&self) -> bool {
        debug_assert_ne!(self.graph, self.index, "a producer publishes two distinct artifacts");
        debug_assert!(self.graph.starts_with(self.out_dir) && self.index.starts_with(self.out_dir));
        [self.graph, self.index]
            .iter()
            .all(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0))
    }
}

// r[impl application_architecture.effect_observation_boundary]
/// Classify the producer's actual effects: the closure read, and for an accepted report the
/// artifacts that read back as published. An accepted report whose artifacts are absent is a
/// contradiction, never a success.
fn classify_producer_effects(
    plan: &mantle_application_contract::EffectPlan,
    accepted: bool,
    read_ok: bool,
    published: Option<ProducerArtifacts<'_>>,
) -> Result<(), RunError> {
    debug_assert!(plan.effects.iter().any(|effect| effect.effect_id.0 == PRODUCER_ARTIFACTS_EFFECT));
    debug_assert!(read_ok || published.is_none(), "an unread closure cannot have published artifacts");
    if accepted && !read_ok {
        return Err(RunError::Internal("foreign producer reported success for an unreadable closure".to_string()));
    }
    let written: Vec<(&str, &Path)> = published
        .filter(ProducerArtifacts::reads_back)
        .map(|artifacts| (PRODUCER_ARTIFACTS_EFFECT, artifacts.out_dir))
        .into_iter()
        .collect();
    foreign_finish_effects(plan, ForeignEffectsSummary {
        is_read_ok: read_ok,
        read_calls: 1,
        store_ok: None,
        written: &written,
        is_rejected: !accepted,
    })
}

/// Classify before the terminal report is emitted; the report, its stream and the exit class stay
/// the producer's own.
fn emit_producer_report(
    plan: &mantle_application_contract::EffectPlan,
    report: ForeignImportCliReport,
    json: bool,
    read_ok: bool,
    published: Option<ProducerArtifacts<'_>>,
) -> Result<(), RunError> {
    classify_producer_effects(plan, report.accepted, read_ok, published)?;
    emit_report(report, json)
}

fn producer_cache_hints(cache_urls: &[String], trust_scope: &str) -> Vec<CacheHint> {
    let hints = cache_urls
        .iter()
        .map(|cache_url| CacheHint {
            cache_url: cache_url.clone(),
            trust_scope: trust_scope.to_string(),
        })
        .collect::<Vec<_>>();
    debug_assert_eq!(hints.len(), cache_urls.len());
    debug_assert!(hints.iter().all(|hint| hint.trust_scope == trust_scope));
    hints
}

fn read_aterm_producer_inputs(
    source_prefix: &str,
    drv_file_specs: &[String],
    drv_dir: Option<&Path>,
) -> Result<Result<Vec<AtermDerivationInput>, Box<ForeignImportCliReport>>, RunError> {
    let mode_count = [!drv_file_specs.is_empty(), drv_dir.is_some()].into_iter().filter(|selected| *selected).count();
    if mode_count == 0 {
        return Ok(Err(Box::new(rejected_report(
            PRODUCE_ATERM_COMMAND,
            diagnostic("missing-aterm-producer-input", None, "provide --drv logical=file inputs or --drv-dir"),
        ))));
    }
    if mode_count != 1 {
        return Ok(Err(Box::new(rejected_report(
            PRODUCE_ATERM_COMMAND,
            diagnostic("aterm-producer-input-mode-conflict", None, "provide exactly one of --drv inputs or --drv-dir"),
        ))));
    }
    let result = if let Some(dir) = drv_dir {
        read_aterm_drv_dir(source_prefix, dir)
    } else {
        read_aterm_drv_specs(drv_file_specs)
    }?;
    debug_assert_eq!(mode_count, 1);
    debug_assert!(mode_count > 0);
    Ok(result)
}

fn read_aterm_drv_specs(
    drv_file_specs: &[String],
) -> Result<Result<Vec<AtermDerivationInput>, Box<ForeignImportCliReport>>, RunError> {
    if drv_file_specs.len() > MAX_ATERM_BUNDLE_DERIVATIONS {
        return Ok(Err(Box::new(rejected_report(
            PRODUCE_ATERM_COMMAND,
            diagnostic(
                "foreign-aterm-derivation-count-out-of-range",
                None,
                "foreign ATerm explicit bundle exceeds the derivation limit",
            ),
        ))));
    }
    let mut inputs = Vec::with_capacity(drv_file_specs.len());
    let mut total_bytes = 0usize;
    for spec in drv_file_specs {
        let (logical_path, file_path) = match parse_aterm_file_spec(spec) {
            Ok(pair) => pair,
            Err(diagnostic) => return Ok(Err(Box::new(rejected_report(PRODUCE_ATERM_COMMAND, diagnostic)))),
        };
        let bytes = match read_aterm_file(&logical_path, &file_path) {
            Ok(bytes) => bytes,
            Err(report) => return Ok(Err(report)),
        };
        if let Err(report) =
            push_bounded_aterm_input(&mut inputs, &mut total_bytes, AtermDerivationInput { logical_path, bytes })
        {
            return Ok(Err(report));
        }
    }
    debug_assert_eq!(inputs.len(), drv_file_specs.len());
    debug_assert!(total_bytes <= MAX_ATERM_BUNDLE_BYTES);
    debug_assert!(!inputs.is_empty());
    Ok(Ok(inputs))
}

fn read_aterm_drv_dir(
    source_prefix: &str,
    drv_dir: &Path,
) -> Result<Result<Vec<AtermDerivationInput>, Box<ForeignImportCliReport>>, RunError> {
    let entries = fs::read_dir(drv_dir).map_err(|error| {
        RunError::Internal(format!("reading foreign import drv dir {}: {error}", drv_dir.display()))
    })?;
    let mut file_paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            RunError::Internal(format!("reading foreign import drv dir {}: {error}", drv_dir.display()))
        })?;
        let file_path = entry.path();
        if file_path.extension().and_then(|extension| extension.to_str()) != Some(DRV_FILE_EXTENSION) {
            continue;
        }
        if file_paths.len() >= MAX_ATERM_BUNDLE_DERIVATIONS {
            return Ok(Err(Box::new(rejected_report(
                PRODUCE_ATERM_COMMAND,
                diagnostic(
                    "foreign-aterm-derivation-count-out-of-range",
                    None,
                    "foreign ATerm directory bundle exceeds the derivation limit",
                ),
            ))));
        }
        file_paths.push(file_path);
    }
    file_paths.sort();
    let file_count = file_paths.len();
    let mut inputs = Vec::with_capacity(file_count);
    let mut total_bytes = 0usize;
    for file_path in file_paths {
        let Some(file_name) = file_path.file_name().and_then(|name| name.to_str()) else {
            return Ok(Err(Box::new(rejected_report(
                PRODUCE_ATERM_COMMAND,
                diagnostic("non-utf8-foreign-derivation-filename", None, "drv directory contains non-UTF-8 filename"),
            ))));
        };
        let logical_path = format!("{source_prefix}/{file_name}");
        let bytes = match read_aterm_file(&logical_path, &file_path) {
            Ok(bytes) => bytes,
            Err(report) => return Ok(Err(report)),
        };
        if let Err(report) =
            push_bounded_aterm_input(&mut inputs, &mut total_bytes, AtermDerivationInput { logical_path, bytes })
        {
            return Ok(Err(report));
        }
    }
    debug_assert_eq!(inputs.len(), file_count);
    debug_assert!(inputs.len() <= MAX_ATERM_BUNDLE_DERIVATIONS);
    debug_assert!(total_bytes <= MAX_ATERM_BUNDLE_BYTES);
    Ok(Ok(inputs))
}

fn push_bounded_aterm_input(
    inputs: &mut Vec<AtermDerivationInput>,
    total_bytes: &mut usize,
    input: AtermDerivationInput,
) -> Result<(), Box<ForeignImportCliReport>> {
    let next_total = total_bytes.checked_add(input.bytes.len()).ok_or_else(|| {
        Box::new(rejected_report(
            PRODUCE_ATERM_COMMAND,
            diagnostic(
                "foreign-aterm-bundle-bytes-out-of-range",
                None,
                "foreign ATerm bundle byte count overflowed while reading",
            ),
        ))
    })?;
    if next_total > MAX_ATERM_BUNDLE_BYTES {
        return Err(Box::new(rejected_report(
            PRODUCE_ATERM_COMMAND,
            diagnostic(
                "foreign-aterm-bundle-bytes-out-of-range",
                None,
                "foreign ATerm bundle exceeds the total byte limit while reading",
            ),
        )));
    }
    *total_bytes = next_total;
    inputs.push(input);
    debug_assert!(*total_bytes <= MAX_ATERM_BUNDLE_BYTES);
    debug_assert!(inputs.len() <= MAX_ATERM_BUNDLE_DERIVATIONS);
    Ok(())
}

fn read_aterm_file(logical_path: &str, file_path: &Path) -> Result<Vec<u8>, Box<ForeignImportCliReport>> {
    let read_limit = MAX_ATERM_DERIVATION_BYTES.checked_add(1).ok_or_else(|| {
        Box::new(rejected_report(
            PRODUCE_ATERM_COMMAND,
            diagnostic("foreign-aterm-read-limit-overflow", None, "ATerm read limit overflowed usize"),
        ))
    })?;
    let read_limit_u64 = u64::try_from(read_limit).map_err(|_| {
        Box::new(rejected_report(
            PRODUCE_ATERM_COMMAND,
            diagnostic("foreign-aterm-read-limit-overflow", None, "ATerm read limit does not fit u64"),
        ))
    })?;
    let file =
        fs::File::open(file_path).map_err(|error| Box::new(unreadable_aterm_report(logical_path, file_path, error)))?;
    let mut reader = file.take(read_limit_u64);
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|error| Box::new(unreadable_aterm_report(logical_path, file_path, error)))?;
    debug_assert!(bytes.len() <= read_limit);
    debug_assert!(read_limit > MAX_ATERM_DERIVATION_BYTES);
    Ok(bytes)
}

fn unreadable_aterm_report(logical_path: &str, file_path: &Path, error: std::io::Error) -> ForeignImportCliReport {
    rejected_report(
        PRODUCE_ATERM_COMMAND,
        diagnostic(
            "unreadable-foreign-derivation-file",
            None,
            &format!("reading {logical_path} from {}: {error}", file_path.display()),
        ),
    )
}

fn parse_prefixed_drv_file_spec(
    spec: &str,
    diagnostic_code: &str,
    format_hint: &str,
) -> Result<(String, PathBuf), ImportDiagnostic> {
    let Some((logical_path, file_path)) = spec.split_once(DRV_SPEC_SEPARATOR) else {
        return Err(diagnostic(diagnostic_code, None, format_hint));
    };
    if logical_path.is_empty() || file_path.is_empty() {
        return Err(diagnostic(diagnostic_code, None, "--drv logical path and file path must both be non-empty"));
    }
    Ok((logical_path.to_string(), PathBuf::from(file_path)))
}

fn parse_aterm_file_spec(spec: &str) -> Result<(String, PathBuf), ImportDiagnostic> {
    parse_prefixed_drv_file_spec(
        spec,
        "malformed-foreign-derivation-input",
        "--drv must be formatted as /store/prefix/name.drv=/path/to/file.drv",
    )
}

fn read_nix_producer_closure(
    derivation_json_path: Option<&Path>,
    drv_file_specs: &[String],
    drv_dir: Option<&Path>,
    root_derivation: &str,
) -> Result<Result<crate::foreign_derivation_import::NixDerivationJsonClosure, Box<ForeignImportCliReport>>, RunError> {
    let mode_count = [
        derivation_json_path.is_some(),
        !drv_file_specs.is_empty(),
        drv_dir.is_some(),
    ]
    .into_iter()
    .filter(|selected| *selected)
    .count();
    if mode_count == 0 {
        return Ok(Err(Box::new(rejected_report(
            PRODUCE_NIX_COMMAND,
            diagnostic(
                "missing-nix-producer-input",
                None,
                "provide --derivation-json, --drv logical=file inputs, or --drv-dir",
            ),
        ))));
    }
    if mode_count != 1 {
        return Ok(Err(Box::new(rejected_report(
            PRODUCE_NIX_COMMAND,
            diagnostic(
                "nix-producer-input-mode-conflict",
                None,
                "provide exactly one of --derivation-json, --drv inputs, or --drv-dir",
            ),
        ))));
    }
    assert_eq!(mode_count, 1, "admitted Nix producer input must select exactly one mode");
    assert!(mode_count > 0, "admitted Nix producer input mode count must be positive");
    if let Some(path) = derivation_json_path {
        return read_nix_derivation_json_closure(path);
    }
    if let Some(dir) = drv_dir {
        return read_nix_aterm_drv_dir_closure(dir, root_derivation);
    }
    read_nix_aterm_drv_closure(drv_file_specs)
}

fn read_nix_derivation_json_closure(
    derivation_json_path: &Path,
) -> Result<Result<crate::foreign_derivation_import::NixDerivationJsonClosure, Box<ForeignImportCliReport>>, RunError> {
    let json_input = match read_json::<NixDerivationJsonExport>(JsonReadRequest {
        path: derivation_json_path,
        artifact: "derivation-json",
        command: PRODUCE_NIX_COMMAND,
    })? {
        Ok(json_input) => json_input,
        Err(report) => return Ok(Err(report)),
    };
    Ok(match normalize_nix_derivation_json_export(json_input) {
        Ok(closure) => Ok(closure),
        Err(diagnostic) => Err(Box::new(rejected_report(PRODUCE_NIX_COMMAND, diagnostic))),
    })
}

fn read_nix_aterm_drv_closure(
    drv_file_specs: &[String],
) -> Result<Result<crate::foreign_derivation_import::NixDerivationJsonClosure, Box<ForeignImportCliReport>>, RunError> {
    assert!(!drv_file_specs.is_empty(), "explicit ATerm closure requires at least one drv file");
    if drv_file_specs.len() > MAX_ATERM_BUNDLE_DERIVATIONS {
        return Ok(Err(Box::new(nix_input_rejection(
            "nix-derivation-count-out-of-range",
            "explicit Nix derivation closure exceeds the file-count limit",
        ))));
    }
    let mut inputs = Vec::with_capacity(drv_file_specs.len());
    let mut total_bytes = 0usize;
    for spec in drv_file_specs {
        let (logical_path, file_path) = match parse_drv_file_spec(spec) {
            Ok(pair) => pair,
            Err(diagnostic) => return Ok(Err(Box::new(rejected_report(PRODUCE_NIX_COMMAND, diagnostic)))),
        };
        let input = match read_nix_aterm_input(&logical_path, &file_path) {
            Ok(input) => input,
            Err(report) => return Ok(Err(report)),
        };
        if let Err(report) = push_bounded_nix_input(&mut inputs, &mut total_bytes, input) {
            return Ok(Err(report));
        }
    }
    parse_reviewed_nix_inputs(&inputs)
}

fn read_nix_aterm_drv_dir_closure(
    drv_dir: &Path,
    root_derivation: &str,
) -> Result<Result<crate::foreign_derivation_import::NixDerivationJsonClosure, Box<ForeignImportCliReport>>, RunError> {
    let inputs = match read_nix_aterm_drv_dir(drv_dir)? {
        Ok(inputs) => inputs,
        Err(report) => return Ok(Err(report)),
    };
    let closure = match parse_reviewed_nix_inputs(&inputs)? {
        Ok(closure) => closure,
        Err(report) => return Ok(Err(report)),
    };
    Ok(match select_nix_derivation_json_closure(&closure, root_derivation) {
        Ok(selected) => Ok(selected),
        Err(diagnostic) => Err(Box::new(rejected_report(PRODUCE_NIX_COMMAND, diagnostic))),
    })
}

fn read_nix_aterm_drv_dir(
    drv_dir: &Path,
) -> Result<Result<Vec<AtermDerivationInput>, Box<ForeignImportCliReport>>, RunError> {
    assert!(!NIX_LOGICAL_STORE_PREFIX.is_empty(), "Nix logical store prefix must not be empty");
    assert!(!DRV_FILE_EXTENSION.is_empty(), "ATerm drv extension must not be empty");
    let entries = fs::read_dir(drv_dir).map_err(|error| {
        RunError::Internal(format!("reading foreign import drv dir {}: {error}", drv_dir.display()))
    })?;
    let mut file_paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            RunError::Internal(format!("reading foreign import drv dir {}: {error}", drv_dir.display()))
        })?;
        let file_path = entry.path();
        if file_path.extension().and_then(|extension| extension.to_str()) != Some(DRV_FILE_EXTENSION) {
            continue;
        }
        if file_paths.len() >= MAX_ATERM_BUNDLE_DERIVATIONS {
            return Ok(Err(Box::new(nix_input_rejection(
                "nix-derivation-count-out-of-range",
                "Nix derivation directory exceeds the file-count limit",
            ))));
        }
        file_paths.push(file_path);
    }
    file_paths.sort();
    read_nix_aterm_paths(&file_paths)
}

fn read_nix_aterm_paths(
    file_paths: &[PathBuf],
) -> Result<Result<Vec<AtermDerivationInput>, Box<ForeignImportCliReport>>, RunError> {
    let mut inputs = Vec::with_capacity(file_paths.len());
    let mut total_bytes = 0usize;
    for file_path in file_paths {
        let Some(file_name) = file_path.file_name().and_then(|name| name.to_str()) else {
            return Ok(Err(Box::new(nix_input_rejection(
                "non-utf8-nix-derivation-filename",
                "Nix derivation directory contains a non-UTF-8 filename",
            ))));
        };
        let logical_path = format!("{NIX_LOGICAL_STORE_PREFIX}/{file_name}");
        let input = match read_nix_aterm_input(&logical_path, file_path) {
            Ok(input) => input,
            Err(report) => return Ok(Err(report)),
        };
        if let Err(report) = push_bounded_nix_input(&mut inputs, &mut total_bytes, input) {
            return Ok(Err(report));
        }
    }
    Ok(Ok(inputs))
}

fn read_nix_aterm_input(
    logical_path: &str,
    file_path: &Path,
) -> Result<AtermDerivationInput, Box<ForeignImportCliReport>> {
    let read_limit = MAX_ATERM_DERIVATION_BYTES.checked_add(1).ok_or_else(|| {
        Box::new(nix_input_rejection(
            "nix-derivation-read-limit-overflow",
            "Nix derivation read limit overflowed usize",
        ))
    })?;
    let read_limit_u64 = u64::try_from(read_limit).map_err(|_| {
        Box::new(nix_input_rejection(
            "nix-derivation-read-limit-overflow",
            "Nix derivation read limit does not fit u64",
        ))
    })?;
    let file = fs::File::open(file_path).map_err(|error| {
        Box::new(nix_input_rejection(
            "unreadable-nix-derivation-file",
            &format!("reading {logical_path} from {}: {error}", file_path.display()),
        ))
    })?;
    let mut bytes = Vec::new();
    file.take(read_limit_u64).read_to_end(&mut bytes).map_err(|error| {
        Box::new(nix_input_rejection(
            "unreadable-nix-derivation-file",
            &format!("reading {logical_path} from {}: {error}", file_path.display()),
        ))
    })?;
    Ok(AtermDerivationInput {
        logical_path: logical_path.to_string(),
        bytes,
    })
}

fn push_bounded_nix_input(
    inputs: &mut Vec<AtermDerivationInput>,
    total_bytes: &mut usize,
    input: AtermDerivationInput,
) -> Result<(), Box<ForeignImportCliReport>> {
    let next_total = total_bytes.checked_add(input.bytes.len()).ok_or_else(|| {
        Box::new(nix_input_rejection(
            "nix-derivation-bundle-bytes-out-of-range",
            "Nix derivation bundle byte count overflowed",
        ))
    })?;
    if next_total > MAX_ATERM_BUNDLE_BYTES {
        return Err(Box::new(nix_input_rejection(
            "nix-derivation-bundle-bytes-out-of-range",
            "Nix derivation bundle exceeds the total byte limit",
        )));
    }
    *total_bytes = next_total;
    inputs.push(input);
    Ok(())
}

fn parse_reviewed_nix_inputs(
    inputs: &[AtermDerivationInput],
) -> Result<Result<crate::foreign_derivation_import::NixDerivationJsonClosure, Box<ForeignImportCliReport>>, RunError> {
    Ok(match parse_prefix_aware_aterm_bundle(NIX_LOGICAL_STORE_PREFIX, inputs) {
        Ok(closure) => Ok(closure),
        Err(diagnostic) => Err(Box::new(rejected_report(PRODUCE_NIX_COMMAND, diagnostic))),
    })
}

fn nix_input_rejection(class: &str, message: &str) -> ForeignImportCliReport {
    rejected_report(PRODUCE_NIX_COMMAND, diagnostic(class, None, message))
}

fn parse_drv_file_spec(spec: &str) -> Result<(String, PathBuf), ImportDiagnostic> {
    parse_prefixed_drv_file_spec(
        spec,
        "malformed-nix-derivation-input",
        "--drv must be formatted as /nix/store/name.drv=/path/to/file.drv",
    )
}

fn validate_inputs(
    graph: ForeignDerivationGraph,
    index: Option<PackageIndex>,
    policy: TranslationPolicy,
    receipt: Option<ImportReceipt>,
) -> ForeignImportCliReport {
    let translated = match translate_foreign_graph(&graph, index.as_ref(), &policy) {
        Ok((_, receipt)) => receipt,
        Err(diagnostic) => return rejected_report(VALIDATE_COMMAND, diagnostic),
    };
    if let Some(receipt) = receipt.as_ref()
        && let Err(diagnostic) = admit_translated_graph(&graph, index.as_ref(), &policy, receipt)
    {
        return rejected_report(VALIDATE_COMMAND, diagnostic);
    }
    accepted_report(VALIDATE_COMMAND, Some(translated), None)
}

struct ForeignPlanInputs<'a> {
    graph: ForeignDerivationGraph,
    index: PackageIndex,
    package: &'a str,
    policy: TranslationPolicy,
    system: &'a str,
    realization_route: Option<&'a str>,
}

fn plan_inputs(inputs: ForeignPlanInputs<'_>) -> ForeignImportCliReport {
    let execution_profile = crunch_build::foreign_profile_for_producer(&inputs.graph.producer.kind);
    plan_inputs_with_profile(inputs, &execution_profile)
}

fn plan_inputs_with_profile(
    inputs: ForeignPlanInputs<'_>,
    execution_profile: &ExecutionProfile,
) -> ForeignImportCliReport {
    let (plan, receipt) = match compile_foreign_executable_plan_with_profile_and_route(
        &crate::foreign_executable_plan::ForeignExecutablePlanCompileRequest {
            graph: &inputs.graph,
            package_index: &inputs.index,
            policy: &inputs.policy,
            package: inputs.package,
            system: inputs.system,
            execution_profile,
            requested_route: inputs.realization_route,
        },
    ) {
        Ok(result) => result,
        Err(diagnostic) => return rejected_report(PLAN_COMMAND, diagnostic),
    };
    accepted_report(PLAN_COMMAND, Some(receipt), Some(plan))
}

fn read_optional_index(
    path: Option<&Path>,
    command: &str,
    port: &impl ForeignEffectPort,
) -> Result<Result<Option<PackageIndex>, Box<ForeignImportCliReport>>, RunError> {
    let Some(path) = path else {
        return Ok(Ok(None));
    };
    port.read::<PackageIndex>(JsonReadRequest {
        path,
        artifact: "package-index",
        command,
    })
    .map(|result| result.map(Some))
}

fn read_optional_receipt(
    path: Option<&Path>,
    command: &str,
    port: &impl ForeignEffectPort,
) -> Result<Result<Option<ImportReceipt>, Box<ForeignImportCliReport>>, RunError> {
    let Some(path) = path else {
        return Ok(Ok(None));
    };
    port.read::<ImportReceipt>(JsonReadRequest {
        path,
        artifact: "receipt",
        command,
    })
    .map(|result| result.map(Some))
}

/// Compare a fresh bounded read of the committed artifact to the submitted value.
fn verify_foreign_written<T: DeserializeOwned + PartialEq>(
    path: &Path,
    expected: &T,
    artifact: &str,
    command: &str,
) -> Result<(), RunError> {
    let observed = read_json::<T>(JsonReadRequest {
        path,
        artifact,
        command,
    })?
    .map_err(|_| RunError::Internal(format!("foreign {artifact} cannot be read back from {}", path.display())))?;
    if observed != *expected {
        return Err(RunError::Internal(format!(
            "foreign {artifact} readback contradicts the written artifact at {}",
            path.display()
        )));
    }
    Ok(())
}

/// Nario's store metadata intentionally exposes Serialize but not Deserialize.
fn verify_foreign_nario_evidence(path: &Path, expected: &NarioSourcePreparationEvidence) -> Result<(), RunError> {
    let observed = read_json::<serde_json::Value>(JsonReadRequest {
        path,
        artifact: "Nario preparation evidence",
        command: PREPARE_SOURCES_COMMAND,
    })?
    .map_err(|_| RunError::Internal(format!("foreign Nario evidence cannot be read back from {}", path.display())))?;
    let expected = serde_json::to_value(expected)
        .map_err(|error| RunError::Internal(format!("serializing foreign Nario evidence for readback: {error}")))?;
    if observed != expected {
        return Err(RunError::Internal(format!("foreign Nario evidence readback contradicts {}", path.display())));
    }
    Ok(())
}

fn read_json<T: DeserializeOwned>(
    request: JsonReadRequest<'_>,
) -> Result<Result<T, Box<ForeignImportCliReport>>, RunError> {
    read_json_with_limit(request, DEFAULT_FOREIGN_JSON_ARTIFACT_BYTES_MAX)
}

fn read_json_with_limit<T: DeserializeOwned>(
    request: JsonReadRequest<'_>,
    max_bytes: u64,
) -> Result<Result<T, Box<ForeignImportCliReport>>, RunError> {
    assert!(max_bytes > 0, "foreign JSON byte limit must be positive");
    let read_limit = max_bytes
        .checked_add(1)
        .ok_or_else(|| RunError::Internal("foreign JSON byte limit overflowed".to_string()))?;
    let file = fs::File::open(request.path).map_err(|error| {
        RunError::Internal(format!("opening foreign import {} {}: {error}", request.artifact, request.path.display()))
    })?;
    let mut contents = Vec::new();
    file.take(read_limit).read_to_end(&mut contents).map_err(|error| {
        RunError::Internal(format!("reading foreign import {} {}: {error}", request.artifact, request.path.display()))
    })?;
    let content_len = u64::try_from(contents.len())
        .map_err(|_| RunError::Internal(format!("{} byte length exceeds u64", request.artifact)))?;
    if content_len > max_bytes {
        return Ok(Err(Box::new(rejected_report(
            request.command,
            diagnostic(
                "foreign-json-bytes-out-of-range",
                None,
                &format!("{} exceeds {max_bytes} bytes", request.artifact),
            ),
        ))));
    }
    match serde_json::from_slice::<T>(&contents) {
        Ok(value) => Ok(Ok(value)),
        Err(error) => Ok(Err(Box::new(rejected_report(
            request.command,
            diagnostic("malformed-json", None, &format!("{}: {error}", request.artifact)),
        )))),
    }
}

fn accepted_report(
    command: &str,
    receipt: Option<ImportReceipt>,
    plan: Option<ForeignExecutablePlan>,
) -> ForeignImportCliReport {
    ForeignImportCliReport {
        schema: CLI_REPORT_SCHEMA.to_string(),
        command: command.to_string(),
        verdict: ACCEPTED_VERDICT.to_string(),
        accepted: true,
        diagnostics: Vec::new(),
        receipt,
        plan,
        producer_artifacts: None,
        non_claims: foreign_import_non_claims(),
    }
}

fn producer_report(command: &str, graph_path: &Path, index_path: &Path) -> ForeignImportCliReport {
    ForeignImportCliReport {
        schema: CLI_REPORT_SCHEMA.to_string(),
        command: command.to_string(),
        verdict: ACCEPTED_VERDICT.to_string(),
        accepted: true,
        diagnostics: Vec::new(),
        receipt: None,
        plan: None,
        producer_artifacts: Some(ProducerArtifactReport {
            graph_path: graph_path.display().to_string(),
            package_index_path: index_path.display().to_string(),
        }),
        non_claims: foreign_import_non_claims(),
    }
}

fn rejected_report(command: &str, diagnostic: ImportDiagnostic) -> ForeignImportCliReport {
    ForeignImportCliReport {
        schema: CLI_REPORT_SCHEMA.to_string(),
        command: command.to_string(),
        verdict: REJECTED_VERDICT.to_string(),
        accepted: false,
        diagnostics: vec![diagnostic],
        receipt: None,
        plan: None,
        producer_artifacts: None,
        non_claims: foreign_import_non_claims(),
    }
}

fn emit_report(report: ForeignImportCliReport, json: bool) -> Result<(), RunError> {
    if json {
        println!("{}", serialize_report(&report)?);
    } else {
        println!("{}", human_report(&report));
    }
    if report.accepted {
        Ok(())
    } else {
        Err(RunError::Reported(FAILURE_EXIT_CODE))
    }
}

fn serialize_report(report: &ForeignImportCliReport) -> Result<String, RunError> {
    serde_json::to_string_pretty(report)
        .map_err(|error| RunError::Internal(format!("{JSON_SERIALIZATION_CONTEXT}: {error}")))
}

fn write_json_file<T: Serialize>(path: &Path, value: &T) -> Result<(), RunError> {
    let contents = serde_json::to_string_pretty(value)
        .map_err(|error| RunError::Internal(format!("{JSON_ARTIFACT_SERIALIZATION_CONTEXT}: {error}")))?;
    fs::write(path, contents)
        .map_err(|error| RunError::Internal(format!("writing foreign import artifact {}: {error}", path.display())))
}

fn human_report(report: &ForeignImportCliReport) -> String {
    assert_eq!(report.schema, CLI_REPORT_SCHEMA, "human output requires the CLI report schema");
    assert!(!report.command.is_empty(), "human output requires a command identity");
    let line_count_max = report.diagnostics.len().saturating_add(report.non_claims.len()).saturating_add(5);
    let mut lines = Vec::with_capacity(line_count_max);
    lines.push(format!("foreign import {}: {}", report.command, report.verdict));
    if report.diagnostics.is_empty() {
        lines.push("diagnostics: none".to_string());
    } else {
        lines.push("diagnostics:".to_string());
        for diagnostic in &report.diagnostics {
            lines.push(format!("- {}: {}", diagnostic.class, diagnostic.message));
        }
    }
    if let Some(artifacts) = report.producer_artifacts.as_ref() {
        lines.push("producer artifacts:".to_string());
        lines.push(format!("- graph: {}", artifacts.graph_path));
        lines.push(format!("- package-index: {}", artifacts.package_index_path));
    }
    lines.push("non-claims:".to_string());
    for non_claim in &report.non_claims {
        lines.push(format!("- {non_claim}"));
    }
    lines.join("\n")
}

fn diagnostic(class: &str, node_id: Option<&str>, message: &str) -> ImportDiagnostic {
    ImportDiagnostic {
        class: class.to_string(),
        node_id: node_id.map(ToOwned::to_owned),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[cfg(unix)]
    #[test]
    fn realization_callback_observes_committed_complete_and_partial_receipts_before_reporting() {
        if let Some(case) = std::env::var_os("MANTLE_FOREIGN_CALLBACK_CASE") {
            run_realization_callback_case(case.to_str().expect("callback scenario must be UTF-8"));
            return;
        }
        for (case, expected_reports) in [("complete", 1), ("partial", 1), ("denied", 0)] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "foreign_import_cmd::tests::realization_callback_observes_committed_complete_and_partial_receipts_before_reporting",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("MANTLE_FOREIGN_CALLBACK_CASE", case)
                .output()
                .expect("callback scenario must launch");
            assert!(
                output.status.success(),
                "callback scenario {case} failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert_eq!(
                stdout.matches("\"schema\":\"mantle-foreign-realization-receipt-v1\"").count(),
                expected_reports,
                "callback scenario {case} emitted an unexpected terminal realization report"
            );
        }
    }

    #[cfg(unix)]
    fn run_realization_callback_case(case: &str) {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/foreign-import");
        let profile =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("config/foreign-execution-profiles/generated/nix.json");
        let plan_path = root.path().join("plan.json");
        let import_receipt_path = root.path().join("import-receipt.json");
        let source_bundle_path = root.path().join("source-bundle.json");
        let realization_receipt_path = root.path().join("realization-receipt.json");
        let output_dir = root.path().join("outputs");
        let state_dir = root.path().join("state");
        fs::create_dir(&output_dir).unwrap();
        let context = || ForeignImportContext {
            output_dir: &output_dir,
            state_dir: &state_dir,
            backend: crunch_store::StoreBackend::Snix,
            base_state_dirs: &[],
            source_admission: None,
            source_bundle_bytes_max: DEFAULT_FOREIGN_JSON_ARTIFACT_BYTES_MAX,
            verbose: false,
            json: true,
        };
        cmd_foreign_import(
            ForeignImportAction::Plan {
                graph: fixture.join("realize-two-node.graph.json"),
                package_index: fixture.join("realize-two-node.index.json"),
                policy: fixture.join("realize-policy.json"),
                package: "two-node".to_string(),
                system: "x86_64-linux".to_string(),
                execution_profile: Some(profile.clone()),
                realization_route: None,
                plan_out: Some(plan_path.clone()),
                receipt_out: Some(import_receipt_path.clone()),
            },
            context(),
        )
        .unwrap();
        let builder = if case == "partial" {
            let failing = root.path().join("failing-builder.sh");
            fs::write(&failing, b"#!/bin/sh\nexit 9\n").unwrap();
            let mut permissions = fs::metadata(&failing).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&failing, permissions).unwrap();
            failing
        } else {
            fixture.join("realize-two-node-builder.sh")
        };
        cmd_foreign_import(
            ForeignImportAction::PrepareSources {
                plan: plan_path.clone(),
                sources: vec![format!("foreign-builder={}", builder.display())],
                nario_v2: Vec::new(),
                nario_trust_unsigned: false,
                nario_trusted_public_keys: Vec::new(),
                nario_evidence_out: None,
                out: source_bundle_path.clone(),
            },
            context(),
        )
        .unwrap();
        let bundle: SourceBundleManifest = serde_json::from_slice(&fs::read(&source_bundle_path).unwrap()).unwrap();
        let called = Cell::new(false);
        let result = cmd_foreign_import_with_observation(
            ForeignImportAction::Realize {
                plan: plan_path,
                import_receipt: import_receipt_path,
                source_bundle: source_bundle_path,
                source_bundle_blake3: bundle.manifest_blake3,
                execution_profiles: vec![profile],
                cache_closure_policy: None,
                roots: Vec::new(),
                receipt_out: realization_receipt_path.clone(),
                jobs: Some(2),
                build_cores: 1,
                substitute: false,
                no_substitute: true,
                offline: true,
                remote: false,
                signing_key: None,
                trusted_builder_public_keys: Vec::new(),
            },
            context(),
            |receipt| {
                called.set(true);
                let written: crate::foreign_realization_receipt::ForeignRealizationReceiptAny =
                    serde_json::from_slice(&fs::read(&realization_receipt_path).unwrap()).unwrap();
                assert_eq!(&written, receipt, "callback must see the committed, classified receipt");
                assert_eq!(receipt.failure().is_some(), case == "partial");
                if case == "denied" {
                    Err(RunError::Internal("foreign callback denied report".to_string()))
                } else {
                    Ok(())
                }
            },
        );
        assert!(called.get(), "callback must run on complete and partial receipts");
        match case {
            "complete" => result.unwrap(),
            "partial" => assert!(matches!(result, Err(RunError::Reported(FAILURE_EXIT_CODE)))),
            "denied" => assert!(
                matches!(&result, Err(RunError::Internal(message)) if message == "foreign callback denied report")
            ),
            _ => panic!("unknown foreign callback scenario: {case}"),
        }
    }

    // r[verify application_architecture.effect_observation_boundary]
    #[test]
    fn realize_effect_plan_declares_route_v2_state_writes_only_when_the_route_requests_them() {
        use mantle_application_contract::EffectKind;
        use mantle_application_contract::EffectMeasure;

        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("state");
        let output_dir = root.path().join("output");
        fs::create_dir_all(&output_dir).unwrap();
        let context = ForeignImportContext {
            output_dir: &output_dir,
            state_dir: &state_dir,
            backend: crunch_store::StoreBackend::Snix,
            base_state_dirs: &[],
            source_admission: None,
            source_bundle_bytes_max: DEFAULT_FOREIGN_JSON_ARTIFACT_BYTES_MAX,
            verbose: false,
            json: true,
        };
        let plan_path = root.path().join("plan.json");
        let receipt_out = root.path().join("realization-receipt.json");
        let realize = |plan: &Path| ForeignImportAction::Realize {
            plan: plan.to_path_buf(),
            import_receipt: root.path().join("import-receipt.json"),
            source_bundle: root.path().join("source-bundle.json"),
            source_bundle_blake3: "a".repeat(64),
            execution_profiles: Vec::new(),
            cache_closure_policy: None,
            roots: vec!["nix:parent".to_string()],
            receipt_out: receipt_out.clone(),
            jobs: None,
            build_cores: 1,
            substitute: true,
            no_substitute: false,
            offline: false,
            remote: false,
            signing_key: None,
            trusted_builder_public_keys: Vec::new(),
        };

        for (route, expected_v2) in [
            ("cache-inputs-build-roots-v2", true),
            ("cache-inputs-build-roots-v1", false),
        ] {
            fs::write(
                &plan_path,
                serde_json::to_vec(&serde_json::json!({
                    "realization_route": route,
                    "roots": [
                        { "node_id": "nix:parent", "target_derivation": "/nix/store/aa-parent.drv" },
                        { "node_id": "nix:other", "target_derivation": "/nix/store/bb-other.drv" }
                    ]
                }))
                .unwrap(),
            )
            .unwrap();
            let plan = foreign_effect_plan(&realize(&plan_path), &context).unwrap().unwrap();
            let effect = |id: &str| plan.effects.iter().find(|effect| effect.effect_id.0 == id);
            let receipt = effect("foreign-realization-receipt").expect("receipt write declared");
            assert_eq!(
                receipt.expected_output,
                mantle_application_contract::EffectOutput::Identity(receipt_out.display().to_string())
            );
            let locks = effect(REALIZATION_LOCKS_EFFECT);
            let index = effect(REALIZATION_BUILT_ROOT_INDEX_EFFECT);
            if expected_v2 {
                let locks = locks.expect("route v2 declares the root locks");
                assert_eq!(locks.kind, EffectKind::WriteFiles);
                assert_eq!(locks.limit, EffectMeasure::Calls(2));
                assert_eq!(
                    locks.expected_output,
                    mantle_application_contract::EffectOutput::Identity(
                        crate::foreign_realization_shell::root_lock_dir(&state_dir).display().to_string()
                    )
                );
                let index = index.expect("route v2 declares the built-root index");
                assert_eq!(index.kind, EffectKind::WriteFiles);
                assert_eq!(index.limit, EffectMeasure::Calls(2));
                assert_eq!(
                    index.expected_output,
                    mantle_application_contract::EffectOutput::Identity(
                        crate::foreign_realization_shell::built_root_index_dir(&state_dir).display().to_string()
                    )
                );
            } else {
                assert!(locks.is_none(), "route v1 declares no root locks");
                assert!(index.is_none(), "route v1 declares no built-root index");
            }
        }

        // An unreadable plan adds no v2 state effects; the command reports the real read error.
        let missing = root.path().join("missing-plan.json");
        let plan = foreign_effect_plan(&realize(&missing), &context).unwrap().unwrap();
        assert!(plan.effects.iter().all(|effect| effect.effect_id.0 != REALIZATION_LOCKS_EFFECT));
        assert!(plan.effects.iter().all(|effect| effect.effect_id.0 != REALIZATION_BUILT_ROOT_INDEX_EFFECT));
    }

    fn producer_plan(out_dir: &Path) -> mantle_application_contract::EffectPlan {
        let out = out_dir.display().to_string();
        let specs = [
            mantle_application_contract::EffectSpec {
                effect_id: "foreign-input-read",
                kind: mantle_application_contract::EffectKind::ReadFiles,
                limit: mantle_application_contract::EffectMeasure::Calls(1),
                expected_output: mantle_application_contract::ExpectedOutput::None,
            },
            mantle_application_contract::EffectSpec {
                effect_id: PRODUCER_ARTIFACTS_EFFECT,
                kind: mantle_application_contract::EffectKind::WriteFiles,
                limit: mantle_application_contract::EffectMeasure::Calls(1),
                expected_output: mantle_application_contract::ExpectedOutput::Identity(&out),
            },
        ];
        mantle_application_contract::plan_effects(mantle_application_contract::CommandFamily::SourceProvenance, &specs)
            .unwrap()
    }

    fn write_artifacts(out_dir: &Path, graph_bytes: &[u8]) -> (PathBuf, PathBuf) {
        let graph = out_dir.join("graph.json");
        let index = out_dir.join("index.json");
        fs::write(&graph, graph_bytes).unwrap();
        fs::write(&index, b"{}").unwrap();
        (graph, index)
    }

    // r[verify application_architecture.effect_observation_boundary]
    #[test]
    fn an_accepted_producer_report_requires_both_artifacts_to_read_back() {
        let root = tempfile::tempdir().unwrap();
        let plan = producer_plan(root.path());
        let (graph, index) = write_artifacts(root.path(), b"{\"nodes\":[]}");
        let published = || ProducerArtifacts {
            out_dir: root.path(),
            graph: &graph,
            index: &index,
        };
        classify_producer_effects(&plan, true, true, Some(published())).expect("both artifacts read back");
        // The adapter claims success but one artifact vanished or is empty: the observation contradicts it.
        fs::write(&graph, b"").unwrap();
        assert!(matches!(
            classify_producer_effects(&plan, true, true, Some(published())),
            Err(RunError::Internal(_))
        ));
        fs::remove_file(&graph).unwrap();
        assert!(matches!(
            classify_producer_effects(&plan, true, true, Some(published())),
            Err(RunError::Internal(_))
        ));
        // No publication at all is also not a success.
        assert!(matches!(classify_producer_effects(&plan, true, true, None), Err(RunError::Internal(_))));
    }

    // r[verify application_architecture.effect_observation_boundary]
    #[test]
    fn a_rejected_producer_report_is_consistent_only_when_nothing_was_published() {
        let root = tempfile::tempdir().unwrap();
        let plan = producer_plan(root.path());
        // A domain rejection after a clean read, and an unreadable input, are both expected failures.
        classify_producer_effects(&plan, false, true, None).expect("rejection after a read");
        classify_producer_effects(&plan, false, false, None).expect("rejection of an unreadable input");
        // An unreadable input cannot have produced a success report.
        assert!(matches!(classify_producer_effects(&plan, true, false, None), Err(RunError::Internal(_))));
    }

    #[test]
    fn foreign_published_artifact_must_read_back_as_the_written_value() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("receipt.json");
        let expected = serde_json::json!({"receipt_blake3":"expected"});
        let port = ForeignHostPort {
            read_calls: Cell::new(0),
            read_limit: 1,
        };
        port.publish(&path, &expected, "test receipt").unwrap();
        fs::write(&path, br#"{"receipt_blake3":"contradicted"}"#).unwrap();

        let mismatch = port.verify_written(&path, &expected, "test receipt", PLAN_COMMAND);
        assert!(mismatch.is_err());
    }

    #[test]
    fn foreign_file_port_denies_a_second_read_before_opening_it() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first.json");
        fs::write(&first, br#"{"first":true}"#).unwrap();
        let port = ForeignHostPort {
            read_calls: Cell::new(0),
            read_limit: 1,
        };
        let observed = port
            .read::<serde_json::Value>(JsonReadRequest {
                path: &first,
                artifact: "first",
                command: VALIDATE_COMMAND,
            })
            .unwrap()
            .unwrap();
        assert_eq!(observed["first"], true);

        let second = root.path().join("unreadable.json");
        let error = port
            .read::<serde_json::Value>(JsonReadRequest {
                path: &second,
                artifact: "second",
                command: VALIDATE_COMMAND,
            })
            .unwrap_err();
        assert!(error.to_string().contains("admitted read limit"));
        assert_eq!(port.read_calls(), 1);
    }

    #[test]
    fn human_report_preserves_diagnostics_and_non_claims() {
        let report = rejected_report(VALIDATE_COMMAND, diagnostic("malformed-json", None, "graph: invalid"));

        let human = human_report(&report);

        assert!(human.contains("foreign import validate: rejected"));
        assert!(human.contains("malformed-json"));
        assert!(human.contains("non-claims"));
        assert!(human.contains("not-build-success"));
    }

    #[test]
    fn plan_inputs_returns_receipt_and_plan_without_process_invocations() {
        let (graph, index) = crate::foreign_derivation_import::guix_like_hello_fixture();
        let policy = fixture_policy();

        let report = plan_inputs(ForeignPlanInputs {
            graph,
            index,
            package: DEFAULT_PACKAGE_NAME,
            policy,
            system: DEFAULT_SYSTEM,
            realization_route: None,
        });
        let plan = report
            .plan
            .as_ref()
            .unwrap_or_else(|| panic!("plan should be present; diagnostics={:?}", report.diagnostics));

        assert!(report.accepted);
        assert_eq!(report.verdict, ACCEPTED_VERDICT);
        assert!(report.receipt.is_some());
        assert!(plan.forbidden_process_invocations.is_empty());
        assert!(plan.non_claims.contains(&"not-build-success".to_string()));
    }

    #[test]
    fn validate_foreign_build_cores_bounds_and_route() {
        let (graph, index) = crate::foreign_derivation_import::guix_like_hello_fixture();
        let mut plan = plan_inputs(ForeignPlanInputs {
            graph,
            index,
            package: DEFAULT_PACKAGE_NAME,
            policy: fixture_policy(),
            system: DEFAULT_SYSTEM,
            realization_route: None,
        })
        .plan
        .unwrap();

        assert!(validate_foreign_build_cores(1, &plan).is_ok());
        assert!(validate_foreign_build_cores(0, &plan).is_err());
        assert!(validate_foreign_build_cores(65, &plan).is_err());
        assert!(validate_foreign_build_cores(4, &plan).is_err());

        plan.realization_route = Some(crate::foreign_executable_plan::CACHE_INPUTS_BUILD_ROOTS_ROUTE.to_string());
        assert!(validate_foreign_build_cores(4, &plan).is_err());

        plan.realization_route = Some(crate::foreign_executable_plan::CACHE_INPUTS_BUILD_OR_REUSE_ROUTE.to_string());
        assert!(validate_foreign_build_cores(4, &plan).is_ok());
        assert!(validate_foreign_build_cores(FOREIGN_BUILD_CORES_MAX, &plan).is_ok());
        assert!(validate_foreign_build_cores(FOREIGN_BUILD_CORES_MAX.saturating_add(1), &plan).is_err());
    }

    fn fixture_policy() -> TranslationPolicy {
        let mut builtin_mappings = std::collections::BTreeMap::new();
        builtin_mappings.insert("fixed-output-fetch".to_string(), "mantle.fetch".to_string());
        TranslationPolicy {
            source_prefixes: vec!["/gnu/store".to_string(), "/nix/store".to_string()],
            target_prefix: "/mantle/store".to_string(),
            rewrite_builder: true,
            rewrite_args: true,
            rewrite_env: true,
            rewrite_sources: true,
            rewrite_declared_references: true,
            allow_embedded_source_payload_rewrite: false,
            builtin_mappings,
            output_path_recompute_mode: "recompute-blake3-v1".to_string(),
            trusted_cache_scopes: std::collections::BTreeSet::new(),
            allowed_sandbox_capabilities: std::collections::BTreeSet::new(),
        }
    }

    #[test]
    fn nario_source_request_core_rejects_archive_key_and_route_limits() {
        let (graph, index) = crate::foreign_derivation_import::guix_like_hello_fixture();
        let report = plan_inputs(ForeignPlanInputs {
            graph,
            index,
            package: DEFAULT_PACKAGE_NAME,
            policy: fixture_policy(),
            system: DEFAULT_SYSTEM,
            realization_route: None,
        });
        let mut plan = report.plan.unwrap();
        let too_many_archives = vec![PathBuf::from("fixture.nario"); NARIO_SOURCE_ARCHIVE_COUNT_MAX.saturating_add(1)];
        let too_many_keys = vec!["key".to_string(); crunch_store::NARIO_V2_TRUSTED_KEYS_MAX.saturating_add(1)];

        assert!(
            validate_nario_source_request(&plan, &too_many_archives, &[])
                .unwrap_err()
                .to_string()
                .contains("archive count")
        );
        assert!(
            validate_nario_source_request(&plan, &[PathBuf::from("fixture.nario")], &too_many_keys)
                .unwrap_err()
                .to_string()
                .contains("key count")
        );
        assert!(validate_nario_source_request(&plan, &[PathBuf::from("fixture.nario")], &[]).is_ok());
        for route in [
            crate::foreign_executable_plan::CACHE_ONLY_PRESERVE_ROUTE,
            crate::foreign_executable_plan::CACHE_INPUTS_BUILD_ROOTS_ROUTE,
        ] {
            plan.realization_route = Some(route.to_string());
            assert!(
                validate_nario_source_request(&plan, &[PathBuf::from("fixture.nario")], &[])
                    .unwrap_err()
                    .to_string()
                    .contains("cache-hydrated plans reject Nario source projection"),
                "{route}"
            );
        }
    }

    #[test]
    fn cache_only_plan_trust_keys_are_loaded_from_bound_cache_urls() {
        const CACHE_KEY: &str = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";
        let (graph, index) = crate::foreign_derivation_import::guix_like_hello_fixture();
        let report = plan_inputs(ForeignPlanInputs {
            graph,
            index,
            package: DEFAULT_PACKAGE_NAME,
            policy: fixture_policy(),
            system: DEFAULT_SYSTEM,
            realization_route: None,
        });
        let mut plan = report.plan.unwrap();
        plan.realization_route = Some(crate::foreign_executable_plan::CACHE_ONLY_PRESERVE_ROUTE.to_string());
        plan.substitution_audit = vec![crate::foreign_derivation_import::SubstitutionAuditEvent {
            node_id: plan.native_units[0].node_id.clone(),
            cache_url: format!("https://cache.nixos.org?trusted_public_keys[0]={CACHE_KEY}"),
            trust_scope: "trusted-binary-cache".to_string(),
            classification: "trusted-substitution-hint".to_string(),
            store_admission_required: true,
        }];
        let keys = trusted_cache_keys_from_plan(&plan).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].to_string(), CACHE_KEY);

        plan.substitution_audit[0].cache_url = "https://cache.nixos.org".to_string();
        assert!(trusted_cache_keys_from_plan(&plan).is_err());
    }

    #[test]
    fn bounded_json_reader_accepts_an_artifact_at_the_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("artifact.json");
        let contents = br#"{"value":7}"#;
        fs::write(&path, contents).unwrap();

        let value = read_json_with_limit::<serde_json::Value>(
            JsonReadRequest {
                path: &path,
                artifact: "fixture",
                command: VALIDATE_COMMAND,
            },
            u64::try_from(contents.len()).unwrap(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(value["value"], 7);
    }

    #[test]
    fn bounded_json_reader_rejects_an_artifact_above_the_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("artifact.json");
        let contents = br#"{"value":7}"#;
        fs::write(&path, contents).unwrap();
        let max_bytes = u64::try_from(contents.len().saturating_sub(1)).unwrap();

        let report = read_json_with_limit::<serde_json::Value>(
            JsonReadRequest {
                path: &path,
                artifact: "fixture",
                command: VALIDATE_COMMAND,
            },
            max_bytes,
        )
        .unwrap()
        .unwrap_err();

        assert_eq!(report.diagnostics.len(), 1);
        assert_eq!(report.diagnostics[0].class, "foreign-json-bytes-out-of-range");
        assert!(report.diagnostics[0].message.contains(&max_bytes.to_string()));
    }

    #[test]
    fn malformed_report_is_rejected() {
        let report = rejected_report(VALIDATE_COMMAND, diagnostic("malformed-json", None, VALID_DIGEST));

        assert!(!report.accepted);
        assert_eq!(report.diagnostics[0].class, "malformed-json");
        assert!(report.receipt.is_none());
        assert!(report.plan.is_none());
    }
}
