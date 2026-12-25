// machine-artifact-public: source-bundle.plan-report
// machine-artifact-public: source-bundle.verify-report
// machine-artifact-public: source-bundle.offline-preflight-report
// machine-artifact-public: source-bundle.manifest-artifacts
// machine-artifact-public: source-bundle.self-build-hydration-report
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use data_encoding::HEXLOWER;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use serde::Deserialize;
use serde::Serialize;
use url::Url;

use crate::errors::RunError;

pub const SOURCE_BUNDLE_FORMAT: &str = "mantle-source-bundle-v1";
pub const SOURCE_BUNDLE_REF_FORMAT: &str = "mantle-source-bundle-ref-v1";
pub const SHARED_SOURCE_RECORDS_DIR_NAME: &str = ".mantle-source-records";
pub const SHARED_TREES_DIR_NAME: &str = "trees";
pub const SOURCE_OFFLINE_PREFLIGHT_FORMAT: &str = "mantle-source-offline-preflight-v1";
pub const BOOTSTRAP_SOURCE_PROFILE_FORMAT: &str = "mantle-bootstrap-source-profile-v1";
pub const SELF_BUILD_HYDRATION_REPORT_FORMAT: &str = "mantle-self-build-source-hydration-v1";
pub const MANTLE_SOURCE_REFRESH_REPORT_FORMAT: &str = "mantle-source-built-profile-refresh-v1";
pub const SOURCE_BUNDLE_VERSION: u32 = 1;
pub const SOURCE_BUNDLE_NON_CLAIM: &str =
    "source bundle evidence proves declared source/input availability and identity only";
pub const BOOTSTRAP_SOURCE_PROFILE_NON_CLAIM: &str =
    "bootstrap source profile proves source/input availability and identity only";
pub const MANTLE_SOURCE_REFRESH_NON_CLAIM: &str =
    "profile refresh proves bounded record preservation and source identity only, not proof completion";
pub const SOURCE_NEXT_ACTION_EXPORT_IMPORT_PIN: &str = "mantle source bundle import-store-path --logical <store-path> --physical <output-store/basename> --trusted-public-keys <pub> --pin (signed store roots); mantle source bundle export --build-root <root.ncl> --to <bundle.json>; mantle source bundle import --from <bundle.json> --pin (materialized fetch sources)";
pub const SOURCE_NEXT_ACTION_REEXPORT_IMPORT_PIN: &str = "mantle source bundle export --build-root <root.ncl> --to <bundle.json>; mantle source bundle import --from <bundle.json> --pin";
pub const SOURCE_NEXT_ACTION_PIN_IMPORTED: &str = "mantle source bundle import --from <bundle.json> --pin";
pub const SOURCE_NEXT_ACTION_INSPECT_ADAPTER: &str =
    "inspect source-bundle adapter metadata and use a supported offline source adapter";
pub const SOURCE_NEXT_ACTION_TRUST_PROVENANCE: &str =
    "import source state carrying trusted-provenance metadata, or rerun an explicit non-offline workflow";
pub const SOURCE_NEXT_ACTION_DECLARE_SOURCE: &str = "export/import/pin the required source bundle, or rerun without --offline-source-preflight when live fetches are intended";
pub const MAX_SOURCE_RECORDS: usize = 65_536;
pub const MAX_SOURCE_FILES_PER_RECORD: usize = 262_144;
pub const MAX_SOURCE_FILE_BYTES: u64 = 67_108_864;
pub const MAX_SOURCE_TOTAL_BYTES: u64 = 1_099_511_627_776;
pub const MAX_SOURCE_ID_BYTES: usize = 512;
pub const MAX_ADAPTER_METADATA_BYTES: usize = 8_192;
pub const MAX_SOURCE_RECORD_METADATA_BYTES: usize = 16_384;
pub const MAX_DERIVED_SOURCE_WALK_NODES: usize = 65_536;

const DERIVATION_FILE_DEPTH_MAX: u32 = 128;
const DERIVATION_FILE_COUNT_MAX: u32 = 4_096;
const DERIVATION_FILE_PATH_BYTES_MAX: usize = 4_096;
const DERIVATION_FILE_EXTENSION: &str = "ncl";
const SINGLE_DERIVATION_FILE_ROOT_COUNT: usize = 1;
#[cfg(test)]
const MAX_DERIVED_SOURCE_WALK_ITEMS: usize = MAX_DERIVED_SOURCE_WALK_NODES.saturating_add(MAX_SOURCE_RECORDS);
const MAX_GIT_REF_INDIRECTIONS: usize = 16;
const BOOTSTRAP_BASE_RECORD_COUNT: usize = 2;
const REQUIRED_HYDRATION_RECORD_CLASS_COUNT: usize = 3;
const REQUIRED_HYDRATION_RECORD_COUNT_PER_CLASS: usize = 1;
const OFFLINE_BLOCKER_CLASS_COUNT: usize = 6;
const BLAKE3_HEX_BYTES: usize = 64;
const NAR_SHA256_HEX_BYTES: usize = 64;
const GIT_OBJECT_ID_HEX_BYTES: usize = 40;
const SYMLINK_PAYLOAD_BYTES: u64 = 0;
const MIN_SOURCE_FILE_CHUNK_COUNT: u32 = 2;
#[cfg(unix)]
const UNIX_EXECUTABLE_FILE_MODE: u32 = 0o755;
#[cfg(unix)]
const UNIX_REGULAR_FILE_MODE: u32 = 0o644;

const ADAPTER_EXTRA_TRUSTED_PROVENANCE_KEY: &str = "trusted-provenance";
const ADAPTER_EXTRA_UNSUPPORTED_KEY: &str = "unsupported";
const ADAPTER_EXTRA_TRUE_VALUE: &str = "true";
const BUILTIN_FETCHURL_BUILDER: &str = "builtin:fetchurl";
const DERIVED_FIXED_URL_ID_PREFIX: &str = "fixed-url";
const DERIVED_STORE_PATH_ID_PREFIX: &str = "store-path";
const DERIVED_VCS_ID_PREFIX: &str = "vcs-snapshot";
const FETCH_ENV_EXECUTABLE_KEY: &str = "executable";
const FETCH_ENV_FETCH_POLICY_KEY: &str = "fetch_policy";
const FETCH_ENV_REV_KEY: &str = "rev";
const FETCH_ENV_TYPE_KEY: &str = "type";
const FETCH_ENV_UNPACK_KEY: &str = "unpack";
const FETCH_ENV_URL_KEY: &str = "url";
const FETCH_ENV_TYPE_GIT: &str = "git";
const DOT_GIT_DIR_NAME: &str = ".git";
const FILE_URL_SCHEME: &str = "file";
const GIT_DIR_POINTER_PREFIX: &str = "gitdir:";
const GIT_HEAD_REF: &str = "HEAD";
const GIT_PACKED_REFS_FILE: &str = "packed-refs";
const GIT_REF_PREFIX: &str = "ref: ";
const GIT_REFS_PREFIX: &str = "refs/";
const PACKED_REF_COMMENT_PREFIX: char = '#';
const PACKED_REF_PEELED_PREFIX: char = '^';
const RECORD_CONTENT_FILES_MARKER: &[u8] = b"files\0";
const RECORD_CONTENT_KIND_MARKER: &[u8] = b"kind\0";
const RECORD_CONTENT_METADATA_MARKER: &[u8] = b"metadata\0";
const RECORD_CONTENT_STORE_ATTESTATION_MARKER: &[u8] = b"store-path-attestation-v1\0";
const SOURCE_OFFLINE_PREFLIGHT_EMPTY_MARKER: &[u8] = b"mantle-source-offline-preflight-empty\0";
const SOURCE_OFFLINE_PREFLIGHT_STATE_MARKER: &[u8] = b"mantle-source-offline-preflight-state\0";
const RECORD_METADATA_BUILDER_KEY: &str = "builder";
const RECORD_METADATA_HASH_ALGO_KEY: &str = "hash_algo";
const RECORD_METADATA_HASH_KEY: &str = "hash";
const RECORD_METADATA_HASH_MODE_KEY: &str = "hash_mode";
const RECORD_METADATA_NAME_KEY: &str = "name";
const RECORD_METADATA_PAYLOAD_ENCODING_KEY: &str = "payload_encoding";
const RECORD_METADATA_SOURCE_KIND_KEY: &str = "source_kind";
const RECORD_METADATA_STORE_PATH_KEY: &str = "store_path";
const RECORD_METADATA_URL_KEY: &str = "url";
const RECORD_METADATA_PROFILE_MODE_KEY: &str = "bootstrap_profile_mode";
const FOREIGN_PAYLOAD_SHAPE_METADATA_KEY: &str = "mantle.foreign.payload-shape";
const FOREIGN_PAYLOAD_SHAPE_FLAT_FILE: &str = "flat-file";
pub(crate) const FOREIGN_SOURCE_PAYLOAD_ID_METADATA: &str = "mantle.foreign.source-payload-id";
pub(crate) const FOREIGN_SOURCE_DESCRIPTOR_DIGEST_METADATA: &str = "mantle.foreign.descriptor-blake3";
pub(crate) const FOREIGN_SOURCE_FOREIGN_PATH_METADATA: &str = "mantle.foreign.path";
pub(crate) const FOREIGN_SOURCE_TARGET_PATH_METADATA: &str = "mantle.foreign.target-path";
const RECORD_METADATA_PROFILE_CLASS_KEY: &str = "bootstrap_profile_class";
const RECORD_METADATA_PROVIDER_KIND_KEY: &str = "provider_kind";
const RECORD_METADATA_PROVIDER_SCHEMA_KEY: &str = "provider_schema_version";
const TARBALL_ARCHIVE_PAYLOAD_ENCODING: &str = "tarball-archive-v1";

const BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED: &str = "musl.cc-native-reduced-v1";
const BOOTSTRAP_PROVIDER_KIND_SOURCE_ROOT: &str = "source-root-v1";
const BOOTSTRAP_PROVIDER_KIND_STAGEX_LINEAGE: &str = "stagex-lineage";
const BOOTSTRAP_PROFILE_CLASS_PROVIDER_ARCHIVE: &str = "provider-archive";
const BOOTSTRAP_PROFILE_CLASS_PROVIDER_MANIFEST: &str = "provider-manifest";
const BOOTSTRAP_PROFILE_CLASS_STAGEX_SEED: &str = "stagex-seed";
const BOOTSTRAP_PROFILE_CLASS_STAGEX_LINEAGE: &str = "stagex-lineage";
const BOOTSTRAP_PROFILE_CLASS_BOOTSTRAP_SOURCE: &str = "bootstrap-source";
const BOOTSTRAP_PROFILE_CLASS_STAGEX_SOURCE_BUNDLE: &str = "stagex-source-bundle";
const BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE: &str = "mantle-source";
const BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS: &str = "vendored-cargo-inputs";
const BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_PRODUCER: &str = "lock-vendor-producer";
const BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_SELECTED_TABLE: &str = "lock-vendor-selected-table";
const BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION: &str = "lock-vendor-acquisition";
const LOCK_VENDOR_PRODUCER_IDENTITY_KEY: &str = "lock_vendor_producer_identity";
const LOCK_VENDOR_PARENT_DRV_PATH_KEY: &str = "lock_vendor_parent_drv_path";
const LOCK_VENDOR_PLAN_DIGEST_KEY: &str = "lock_vendor_canonical_plan_digest";
const LOCK_VENDOR_SELECTED_TABLE_IDENTITY_KEY: &str = "lock_vendor_selected_table_identity";
const LOCK_VENDOR_LOCK_CONTENT_KEY: &str = "lock_vendor_cargo_lock_blake3";
const LOCK_VENDOR_OUTPUT_STORE_PATH_KEY: &str = "lock_vendor_output_store_path";
const LOCK_VENDOR_OUTPUT_CONTENT_KEY: &str = "lock_vendor_output_tree_blake3";
const LOCK_VENDOR_EXCLUDED_PAYLOAD_KEY: &str = "lock_vendor_excluded_payload_bytes";
const LOCK_VENDOR_EXCLUDED_CONTENT_KEY: &str = "lock_vendor_excluded_tree_blake3";
const BOOTSTRAP_PROFILE_CLASS_TOOLCHAIN_SOURCE_ROOT: &str = "toolchain-source-root";
const BOOTSTRAP_PROFILE_CLASS_PROOF_INPUT: &str = "proof-input";
const BOOTSTRAP_PROFILE_INDEX_WIDTH: usize = 4;

const RECORD_SPEC_SEPARATOR: char = ':';
const SOURCE_STATE_DIR: &str = "source-bundles";
const SOURCE_RECORDS_DIR: &str = "records";
const SOURCE_PINS_DIR: &str = "pins";
const TEMP_FILE_EXTENSION: &str = "tmp";
const SOURCE_REFRESH_TEMP_FILE_EXTENSION: &str = "source-refresh-tmp";
const HYDRATION_STAGING_PREFIX: &str = ".mantle-self-build-hydration-";
const VENDOR_DEPS_DIR_NAME: &str = "vendor-deps";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum SourceRecordKind {
    FixedUrl,
    LocalPath,
    VcsSnapshot,
    PackageMirror,
    BootstrapArchive,
    ProviderManifest,
    ToolchainSourceRoot,
    ProofInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceAdapterMetadata {
    pub adapter: String,
    pub lock_identity: String,
    pub offline_control: String,
    pub generated_source_boundary: String,
    pub extra: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFileEntry {
    pub path: String,
    pub file_type: SourceFileType,
    pub executable: bool,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symlink_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_count: Option<u32>,
    pub blake3: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceFileType {
    Regular,
    Symlink,
}

fn empty_source_record_metadata() -> BTreeMap<String, String> {
    BTreeMap::new()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorePathAttestation {
    pub logical_store_path: String,
    pub nar_sha256: String,
    pub nar_size: u64,
    pub signed_fingerprint_blake3: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRecord {
    pub kind: SourceRecordKind,
    pub identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter: Option<SourceAdapterMetadata>,
    #[serde(default = "empty_source_record_metadata", skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    pub payload_bytes: u64,
    pub content_blake3: String,
    pub files: Vec<SourceFileEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_path_attestation: Option<StorePathAttestation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceBundleManifest {
    pub format: String,
    pub version: u32,
    pub store_prefix: String,
    pub roots: Vec<String>,
    pub records: Vec<SourceRecord>,
    pub manifest_blake3: String,
    pub non_claim: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRecordRef {
    pub kind: SourceRecordKind,
    pub identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter: Option<SourceAdapterMetadata>,
    #[serde(default = "empty_source_record_metadata", skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    pub payload_bytes: u64,
    pub content_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_path_attestation: Option<StorePathAttestation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceBundleRefManifest {
    pub format: String,
    pub version: u32,
    pub store_prefix: String,
    pub roots: Vec<String>,
    pub records_dir: String,
    pub records: Vec<SourceRecordRef>,
    pub manifest_blake3: String,
    pub non_claim: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SharedStoreWriteStats {
    pub(crate) bytes_written: u64,
    pub(crate) bytes_shared: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceBundlePlanReport {
    pub format: &'static str,
    pub store_prefix: String,
    pub record_count: u32,
    pub payload_bytes: u64,
    pub ready_class: SourceReadiness,
    pub records: Vec<SourceRecordSummary>,
    pub non_claim: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceBundleImportReport {
    pub imported_count: u32,
    pub skipped_present_count: u32,
    pub pinned: bool,
    pub manifest_blake3: String,
    pub records: Vec<SourceRecordSummary>,
    pub non_claim: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceBundleVerifyReport {
    pub manifest_blake3: String,
    pub ready_class: SourceReadiness,
    pub missing_records: Vec<String>,
    pub stale_records: Vec<String>,
    pub unsupported_records: Vec<String>,
    pub untrusted_records: Vec<String>,
    pub non_claim: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceOfflinePreflightReport {
    pub format: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_blake3: Option<String>,
    pub source_state_blake3: String,
    pub ready_class: SourceReadiness,
    pub record_count: u32,
    pub missing_records: Vec<String>,
    pub stale_records: Vec<String>,
    pub unsupported_records: Vec<String>,
    pub untrusted_records: Vec<String>,
    pub network_required_records: Vec<String>,
    pub unpinned_records: Vec<String>,
    pub next_actions: Vec<SourceOfflinePreflightNextAction>,
    pub records: Vec<SourceRecordSummary>,
    pub non_claim: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceOfflinePreflightNextAction {
    pub blocker_class: &'static str,
    pub command_hint: &'static str,
    pub description: &'static str,
}

#[derive(Debug)]
pub struct SourceFetchOverridePlan {
    pub report: SourceOfflinePreflightReport,
    pub overrides: Vec<crunch_build::FetchSourceOverride>,
    _scratch_dirs: Vec<tempfile::TempDir>,
}

const OFFLINE_VENDOR_CACHE_FORMAT: &str = "mantle-lock-vendor-offline-cache-v1";
const OFFLINE_VENDOR_LOCAL_PROVENANCE: &str = "local-integrity-observation-v1";
const MAX_OFFLINE_VENDOR_CACHE_BYTES: u64 = 2 * 1024 * 1024;

/// A locally signed store inventory. Its signer attests checked bytes and
/// reviewed pins, not upstream publisher identity or live URL availability.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OfflineVendorCache {
    format: String,
    provenance: String,
    store_prefix: String,
    source_bundle_store_path: String,
    reviewed_table: String,
    artifacts: Vec<OfflineVendorArtifact>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OfflineVendorArtifact {
    name: String,
    version: String,
    sha256: String,
    hash_mode: String,
    fetch_url: String,
    git_rev: Option<String>,
    store_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BootstrapSourceBundleMode {
    LegacySeed,
    SourceRoot,
    SelfBuildProof,
    FreshCloneInputs,
    FreshCloneFixedPoint,
    FreshCloneLockVendorInputs,
    FreshCloneLockVendorFixedPoint,
    SourceBuiltFixedPoint,
}

impl BootstrapSourceBundleMode {
    pub fn parse(value: &str) -> Result<Self, RunError> {
        match value {
            "legacy-seed" => Ok(Self::LegacySeed),
            "source-root" => Ok(Self::SourceRoot),
            "self-build-proof" => Ok(Self::SelfBuildProof),
            "fresh-clone-inputs" => Ok(Self::FreshCloneInputs),
            "fresh-clone-fixed-point" => Ok(Self::FreshCloneFixedPoint),
            "source-built-fixed-point" => Ok(Self::SourceBuiltFixedPoint),
            "fresh-clone-lock-vendor-inputs" => Ok(Self::FreshCloneLockVendorInputs),
            "fresh-clone-lock-vendor-fixed-point" => Ok(Self::FreshCloneLockVendorFixedPoint),
            other => Err(RunError::Internal(format!("unsupported bootstrap source profile mode '{other}'"))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LegacySeed => "legacy-seed",
            Self::SourceRoot => "source-root",
            Self::SelfBuildProof => "self-build-proof",
            Self::FreshCloneInputs => "fresh-clone-inputs",
            Self::FreshCloneFixedPoint => "fresh-clone-fixed-point",
            Self::FreshCloneLockVendorInputs => "fresh-clone-lock-vendor-inputs",
            Self::FreshCloneLockVendorFixedPoint => "fresh-clone-lock-vendor-fixed-point",
            Self::SourceBuiltFixedPoint => "source-built-fixed-point",
        }
    }

    fn expected_provider_kind(self) -> &'static str {
        match self {
            Self::LegacySeed
            | Self::SelfBuildProof
            | Self::FreshCloneInputs
            | Self::FreshCloneFixedPoint
            | Self::FreshCloneLockVendorInputs
            | Self::FreshCloneLockVendorFixedPoint => BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED,
            Self::SourceRoot => BOOTSTRAP_PROVIDER_KIND_SOURCE_ROOT,
            Self::SourceBuiltFixedPoint => BOOTSTRAP_PROVIDER_KIND_STAGEX_LINEAGE,
        }
    }

    fn requires_full_self_build_inputs(self) -> bool {
        matches!(self, Self::SelfBuildProof | Self::SourceBuiltFixedPoint | Self::FreshCloneLockVendorFixedPoint)
    }

    fn requires_vendor_inputs(self) -> bool {
        matches!(
            self,
            Self::SelfBuildProof | Self::FreshCloneInputs | Self::FreshCloneFixedPoint | Self::SourceBuiltFixedPoint
        )
    }

    fn requires_bootstrap_sources(self) -> bool {
        !matches!(
            self,
            Self::FreshCloneInputs
                | Self::FreshCloneFixedPoint
                | Self::FreshCloneLockVendorInputs
                | Self::FreshCloneLockVendorFixedPoint
        )
    }

    fn requires_supplemental_fetch_closure(self) -> bool {
        matches!(
            self,
            Self::FreshCloneFixedPoint | Self::SourceBuiltFixedPoint | Self::FreshCloneLockVendorFixedPoint
        )
    }

    fn is_lock_vendor(self) -> bool {
        matches!(self, Self::FreshCloneLockVendorInputs | Self::FreshCloneLockVendorFixedPoint)
    }

    fn hydration_authority_classes(self) -> (&'static str, &'static str) {
        if self == Self::SourceBuiltFixedPoint {
            return (BOOTSTRAP_PROFILE_CLASS_STAGEX_SEED, BOOTSTRAP_PROFILE_CLASS_STAGEX_LINEAGE);
        }
        (BOOTSTRAP_PROFILE_CLASS_PROVIDER_ARCHIVE, BOOTSTRAP_PROFILE_CLASS_PROVIDER_MANIFEST)
    }
}

#[derive(Debug, Clone)]
pub struct LockVendorProfileInputs {
    pub producer: PathBuf,
    pub selected_table: PathBuf,
    pub output: PathBuf,
    pub parent_drv_path: String,
    pub canonical_plan_digest: String,
    pub excluded_vendor: PathBuf,
}

#[derive(Debug, Clone)]
pub struct BootstrapSourceBundleProfileInput {
    pub mode: BootstrapSourceBundleMode,
    pub provider_archive: PathBuf,
    pub provider_manifest: PathBuf,
    pub bootstrap_sources: Vec<PathBuf>,
    pub stagex_source_bundle: Option<PathBuf>,
    pub mantle_source: Option<PathBuf>,
    pub vendor_deps: Option<PathBuf>,
    pub toolchain_source_root: Option<PathBuf>,
    pub proof_inputs: Vec<PathBuf>,
    pub supplemental_records: Vec<SourceRecord>,
    pub lock_vendor: Option<LockVendorProfileInputs>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BootstrapSourceBundleProfileReport {
    pub format: &'static str,
    pub mode: BootstrapSourceBundleMode,
    pub manifest_blake3: String,
    pub required_record_count: u32,
    pub provider_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_vendor_payload_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_vendor_producer_identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_vendor_parent_drv_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_vendor_plan_digest: Option<String>,
    pub non_claim: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MantleSourceRefreshReport {
    pub format: &'static str,
    pub input_manifest_blake3: String,
    pub output_manifest_blake3: String,
    pub previous_mantle_source_blake3: String,
    pub replacement_mantle_source_blake3: String,
    pub preserved_record_count: u32,
    pub added_record_count: u32,
    pub non_claim: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelfBuildHydrationReport {
    pub format: &'static str,
    pub manifest_blake3: String,
    pub vendor_content_blake3: String,
    pub provider_archive_content_blake3: String,
    pub imported_record_count: u32,
    pub existing_record_count: u32,
    pub pinned: bool,
    pub non_claim: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SelfBuildHydrationPlan {
    vendor_record_index: usize,
    provider_archive_record_index: usize,
    provider_manifest_record_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BootstrapProviderProfileMetadata {
    provider_kind: String,
    schema_version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFetchBlocker {
    MissingSourceState,
    StaleSourceState,
    UnsupportedSourceAdapter,
    UntrustedSourceAdapter,
    NetworkRequiredSource,
    UnpinnedSourceState,
    MissingMaterializedPayload,
}

impl SourceFetchBlocker {
    pub fn reason_code(self) -> &'static str {
        match self {
            Self::MissingSourceState => "missing-source-state",
            Self::StaleSourceState => "stale-source-state",
            Self::UnsupportedSourceAdapter => "unsupported-source-adapter",
            Self::UntrustedSourceAdapter => "untrusted-source-adapter",
            Self::NetworkRequiredSource => "network-required-source",
            Self::UnpinnedSourceState => "unpinned-source-state",
            Self::MissingMaterializedPayload => "missing-materialized-payload",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceRecordSummary {
    pub kind: SourceRecordKind,
    pub identity: String,
    pub payload_bytes: u64,
    pub content_blake3: String,
    pub file_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceReadiness {
    Ready,
    Missing,
    Stale,
    Unsupported,
    Untrusted,
    NetworkRequired,
    Unpinned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSpec {
    pub kind: SourceRecordKind,
    pub identity: String,
    pub path: PathBuf,
    pub adapter: Option<SourceAdapterMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForeignSourcePathBinding {
    pub(crate) payload_id: String,
    pub(crate) path: PathBuf,
}

struct SourceRecordPathRequest<'a> {
    kind: SourceRecordKind,
    identity: String,
    path: &'a Path,
    store_prefix: &'a str,
    metadata: BTreeMap<String, String>,
    adapter: Option<SourceAdapterMetadata>,
    is_skipping_git_dir: bool,
    allow_large_file_chunks: bool,
    root_entry_allowlist: Option<&'a [&'a str]>,
    skip_lock_vendor_table: bool,
}

struct BootstrapProfileRecordRequest<'a> {
    kind: SourceRecordKind,
    identity: String,
    path: &'a Path,
    mode: BootstrapSourceBundleMode,
    class: &'a str,
    provider_metadata: Option<&'a BootstrapProviderProfileMetadata>,
    store_prefix: &'a str,
}

struct BootstrapProfileSequenceRequest<'a> {
    paths: &'a [PathBuf],
    kind: SourceRecordKind,
    mode: BootstrapSourceBundleMode,
    class: &'a str,
    store_prefix: &'a str,
}

struct SourceEntryCollection {
    files: Vec<SourceFileEntry>,
    payload_bytes: u64,
    visited_nodes_len: usize,
}

struct Blake3HexValidation<'a> {
    value: &'a str,
    label: &'a str,
}

struct OfflineBlockerSets<'a> {
    missing_ids: &'a [String],
    stale_ids: &'a [String],
    unsupported_ids: &'a [String],
    untrusted_ids: &'a [String],
    network_required_ids: &'a [String],
    unpinned_ids: &'a [String],
}

struct OfflineNextActionRule {
    is_enabled: bool,
    blocker_class: &'static str,
    command_hint: &'static str,
    description: &'static str,
}

struct GitPackedRefMatch<'a> {
    line: &'a str,
    revision: &'a str,
}

pub struct SourceStoreTrust<'a> {
    pub output_dir: &'a Path,
    pub backend: crunch_store::StoreBackend,
    pub trusted_keys: &'a [nix_compat::narinfo::VerifyingKey],
}

struct StorePathLookup<'a> {
    store_prefix: &'a str,
    logical_store_path: &'a str,
}

struct StorePathSourceRequest<'a> {
    source_path: &'a str,
    store_prefix: &'a str,
}

struct SourceBundleCliContext<'a> {
    state_dir: &'a Path,
    store_prefix: &'a str,
    is_json_output: bool,
    store_trust: Option<SourceStoreTrust<'a>>,
}

/// Host authority selected by the source command before executing its plan.
trait SourceBundleEffectPort {
    fn capture(
        &mut self,
        sources: &[String],
        roots: &[PathBuf],
        imports: &[PathBuf],
        prefix: &str,
    ) -> Result<SourceBundleManifest, RunError>;
    fn export(
        &mut self,
        sources: &[String],
        roots: &[PathBuf],
        imports: &[PathBuf],
        context: &SourceBundleCliContext<'_>,
        cached_fetches: &[String],
        fetch_missing: bool,
    ) -> Result<(SourceBundleManifest, u32), RunError>;
    fn read(&mut self, path: &Path) -> Result<(SourceBundleManifest, u64), RunError>;
    fn read_with_records_dir(&mut self, path: &Path) -> Result<(SourceBundleManifest, u64, Option<PathBuf>), RunError>;
    fn publish(&mut self, path: &Path, manifest: &SourceBundleManifest, replace: bool) -> Result<(), RunError>;
    fn publish_shared(
        &mut self,
        path: &Path,
        records_dir: &Path,
        manifest: &SourceBundleManifest,
        replace: bool,
    ) -> Result<SharedStoreWriteStats, RunError>;
    fn import(
        &mut self,
        manifest: &SourceBundleManifest,
        state: &Path,
        pin: bool,
    ) -> Result<SourceBundleImportReport, RunError>;
    fn hydrate(
        &mut self,
        manifest: &SourceBundleManifest,
        digest: &str,
        checkout: &Path,
        state: &Path,
    ) -> Result<SelfBuildHydrationReport, RunError>;
    fn hydrate_lock_vendor(
        &mut self,
        manifest: &SourceBundleManifest,
        digest: &str,
        checkout: &Path,
        state: &Path,
        producer_output: &Path,
        parent_drv_path: &str,
        canonical_plan_digest: &str,
    ) -> Result<SelfBuildHydrationReport, RunError>;
    fn verify_state(
        &mut self,
        manifest: &SourceBundleManifest,
        state: &Path,
    ) -> Result<SourceBundleVerifyReport, RunError>;
    fn preflight_roots(
        &mut self,
        roots: &[PathBuf],
        imports: &[PathBuf],
        context: &SourceBundleCliContext<'_>,
    ) -> Result<SourceOfflinePreflightReport, RunError>;
    fn preflight_manifest(
        &mut self,
        manifest: &SourceBundleManifest,
        state: &Path,
        trust: Option<&SourceStoreTrust<'_>>,
    ) -> Result<SourceOfflinePreflightReport, RunError>;
    fn bootstrap(
        &mut self,
        input: &BootstrapSourceBundleProfileInput,
        prefix: &str,
    ) -> Result<SourceBundleManifest, RunError>;
    fn supplementary(&mut self, paths: &[PathBuf], refresh: bool) -> Result<Vec<SourceRecord>, RunError>;
    fn refreshed_record(
        &mut self,
        path: &Path,
        kind: SourceRecordKind,
        identity: &str,
        class: &str,
        prefix: &str,
    ) -> Result<SourceRecord, RunError>;
    fn published_bytes(&mut self, path: &Path) -> Result<u64, RunError>;
    fn confirm_bundle(&mut self, path: &Path, expected: &SourceBundleManifest) -> Result<u64, RunError>;
    fn confirm_state(
        &mut self,
        manifest: &SourceBundleManifest,
        state: &Path,
        require_pin: bool,
    ) -> Result<u32, RunError>;
    fn confirm_vendor(&mut self, manifest: &SourceBundleManifest, checkout: &Path) -> Result<u64, RunError>;
    fn render<T: Serialize>(&mut self, value: &T) -> Result<String, RunError>;
}

struct SourceBundleFilePort;

impl SourceBundleEffectPort for SourceBundleFilePort {
    fn capture(
        &mut self,
        sources: &[String],
        roots: &[PathBuf],
        imports: &[PathBuf],
        prefix: &str,
    ) -> Result<SourceBundleManifest, RunError> {
        plan_from_cli_inputs(sources, roots, imports, prefix)
    }
    fn export(
        &mut self,
        sources: &[String],
        roots: &[PathBuf],
        imports: &[PathBuf],
        context: &SourceBundleCliContext<'_>,
        cached_fetches: &[String],
        fetch_missing: bool,
    ) -> Result<(SourceBundleManifest, u32), RunError> {
        export_from_cli_inputs(
            sources,
            roots,
            imports,
            cached_fetches,
            context.store_prefix,
            context.state_dir,
            fetch_missing,
        )
    }
    fn read(&mut self, path: &Path) -> Result<(SourceBundleManifest, u64), RunError> {
        let manifest = read_source_bundle(path)?;
        let bytes = self.published_bytes(path)?;
        Ok((manifest, bytes))
    }
    fn read_with_records_dir(&mut self, path: &Path) -> Result<(SourceBundleManifest, u64, Option<PathBuf>), RunError> {
        let (manifest, records_dir) = read_source_bundle_with_records_dir(path)?;
        let bytes = self.published_bytes(path)?;
        Ok((manifest, bytes, records_dir))
    }
    fn publish(&mut self, path: &Path, manifest: &SourceBundleManifest, replace: bool) -> Result<(), RunError> {
        if replace {
            write_source_bundle(path, manifest)
        } else {
            write_source_bundle_no_replace(path, manifest)
        }
    }
    fn publish_shared(
        &mut self,
        path: &Path,
        records_dir: &Path,
        manifest: &SourceBundleManifest,
        replace: bool,
    ) -> Result<SharedStoreWriteStats, RunError> {
        write_referenced_source_bundle(path, records_dir, manifest, replace)
    }
    fn import(
        &mut self,
        manifest: &SourceBundleManifest,
        state: &Path,
        pin: bool,
    ) -> Result<SourceBundleImportReport, RunError> {
        import_source_bundle(manifest, state, pin)
    }
    fn hydrate(
        &mut self,
        manifest: &SourceBundleManifest,
        digest: &str,
        checkout: &Path,
        state: &Path,
    ) -> Result<SelfBuildHydrationReport, RunError> {
        hydrate_self_build_source_bundle(manifest, digest, checkout, state)
    }
    fn hydrate_lock_vendor(
        &mut self,
        manifest: &SourceBundleManifest,
        digest: &str,
        checkout: &Path,
        state: &Path,
        producer_output: &Path,
        parent_drv_path: &str,
        canonical_plan_digest: &str,
    ) -> Result<SelfBuildHydrationReport, RunError> {
        hydrate_lock_vendor_source_bundle(
            manifest,
            digest,
            checkout,
            state,
            producer_output,
            parent_drv_path,
            canonical_plan_digest,
        )
    }
    fn verify_state(
        &mut self,
        manifest: &SourceBundleManifest,
        state: &Path,
    ) -> Result<SourceBundleVerifyReport, RunError> {
        verify_source_bundle_state(manifest, state)
    }
    fn preflight_roots(
        &mut self,
        roots: &[PathBuf],
        imports: &[PathBuf],
        context: &SourceBundleCliContext<'_>,
    ) -> Result<SourceOfflinePreflightReport, RunError> {
        offline_preflight_for_build_roots(
            roots,
            imports,
            context.state_dir,
            context.store_prefix,
            context.store_trust.as_ref(),
        )
    }
    fn preflight_manifest(
        &mut self,
        manifest: &SourceBundleManifest,
        state: &Path,
        trust: Option<&SourceStoreTrust<'_>>,
    ) -> Result<SourceOfflinePreflightReport, RunError> {
        offline_preflight_for_manifest(manifest, state, trust)
    }
    fn bootstrap(
        &mut self,
        input: &BootstrapSourceBundleProfileInput,
        prefix: &str,
    ) -> Result<SourceBundleManifest, RunError> {
        plan_bootstrap_source_bundle_profile(input, prefix)
    }
    fn supplementary(&mut self, paths: &[PathBuf], refresh: bool) -> Result<Vec<SourceRecord>, RunError> {
        if refresh {
            read_refresh_supplemental_bundle_records(paths)
        } else {
            read_supplemental_bundle_records(paths)
        }
    }
    fn refreshed_record(
        &mut self,
        path: &Path,
        kind: SourceRecordKind,
        identity: &str,
        class: &str,
        prefix: &str,
    ) -> Result<SourceRecord, RunError> {
        bootstrap_profile_record(BootstrapProfileRecordRequest {
            kind,
            identity: identity.to_string(),
            path,
            mode: BootstrapSourceBundleMode::SourceBuiltFixedPoint,
            class,
            provider_metadata: None,
            store_prefix: prefix,
        })
    }
    fn published_bytes(&mut self, path: &Path) -> Result<u64, RunError> {
        fs::metadata(path)
            .map(|metadata| metadata.len())
            .map_err(|error| RunError::Internal(format!("reading source bundle {} metadata: {error}", path.display())))
    }
    fn confirm_bundle(&mut self, path: &Path, expected: &SourceBundleManifest) -> Result<u64, RunError> {
        observed_source_bundle_bytes(path, expected)
    }
    fn confirm_state(
        &mut self,
        manifest: &SourceBundleManifest,
        state: &Path,
        require_pin: bool,
    ) -> Result<u32, RunError> {
        observed_imported_source_state(manifest, state, require_pin)
    }
    fn confirm_vendor(&mut self, manifest: &SourceBundleManifest, checkout: &Path) -> Result<u64, RunError> {
        observed_hydrated_vendor_bytes(manifest, checkout)
    }
    fn render<T: Serialize>(&mut self, value: &T) -> Result<String, RunError> {
        render_json(value)
    }
}

#[cfg(test)]
enum DerivationSourceWalkItem<'a> {
    Derivation(&'a crunch_glue::CrunchDerivation),
    StorePath(&'a str),
}

struct DerivationFileSourceWalker<'a> {
    import_paths: &'a [OsString],
    store_prefix: &'a str,
    records: Vec<SourceRecord>,
    visiting: BTreeSet<PathBuf>,
    completed_outputs: BTreeMap<PathBuf, BTreeSet<String>>,
    visited_derivation_count: usize,
    resolved_file_count: u32,
}

impl std::str::FromStr for SourceRecordKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "fixed-url" => Ok(Self::FixedUrl),
            "local-path" => Ok(Self::LocalPath),
            "vcs-snapshot" => Ok(Self::VcsSnapshot),
            "package-mirror" => Ok(Self::PackageMirror),
            "bootstrap-archive" => Ok(Self::BootstrapArchive),
            "provider-manifest" => Ok(Self::ProviderManifest),
            "toolchain-source-root" => Ok(Self::ToolchainSourceRoot),
            "proof-input" => Ok(Self::ProofInput),
            other => Err(format!("unsupported source kind '{other}'")),
        }
    }
}

pub fn parse_source_spec(raw: &str) -> Result<SourceSpec, RunError> {
    let parts = raw.splitn(3, RECORD_SPEC_SEPARATOR).collect::<Vec<_>>();
    if parts.len() != 3 {
        return Err(RunError::Internal(format!("source spec must be kind:identity:path, got '{raw}'")));
    }
    let kind = parts[0].parse::<SourceRecordKind>().map_err(RunError::Internal)?;
    validate_identity(parts[1])?;
    Ok(SourceSpec {
        kind,
        identity: parts[1].to_string(),
        path: PathBuf::from(parts[2]),
        adapter: None,
    })
}

pub fn plan_source_bundle(specs: &[SourceSpec], store_prefix: &str) -> Result<SourceBundleManifest, RunError> {
    let records = canonicalize_source_specs(specs, store_prefix)?;
    assemble_source_bundle(records, store_prefix)
}

pub(crate) fn plan_empty_source_bundle(store_prefix: &str) -> Result<SourceBundleManifest, RunError> {
    if !store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!("store prefix must be absolute: {store_prefix}")));
    }
    let mut manifest = SourceBundleManifest {
        format: SOURCE_BUNDLE_FORMAT.to_string(),
        version: SOURCE_BUNDLE_VERSION,
        store_prefix: store_prefix.to_string(),
        roots: Vec::new(),
        records: Vec::new(),
        manifest_blake3: String::new(),
        non_claim: SOURCE_BUNDLE_NON_CLAIM.to_string(),
    };
    manifest.manifest_blake3 = digest_manifest_without_digest(&manifest)?;
    Ok(manifest)
}

pub(crate) fn validate_empty_source_bundle(manifest: &SourceBundleManifest) -> Result<(), RunError> {
    if manifest.format != SOURCE_BUNDLE_FORMAT
        || manifest.version != SOURCE_BUNDLE_VERSION
        || !manifest.store_prefix.starts_with('/')
        || !manifest.roots.is_empty()
        || !manifest.records.is_empty()
        || manifest.non_claim != SOURCE_BUNDLE_NON_CLAIM
    {
        return Err(RunError::Internal("empty source bundle structure is invalid".to_string()));
    }
    let observed_digest = digest_manifest_without_digest(manifest)?;
    if manifest.manifest_blake3 != observed_digest {
        return Err(RunError::Internal("empty source bundle manifest BLAKE3 is stale".to_string()));
    }
    Ok(())
}

pub(crate) fn digest_bound_foreign_source_path(payload_id: &str, path: &Path) -> Result<String, RunError> {
    let records = canonicalize_bound_foreign_source_specs(
        &[SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: payload_id.to_string(),
            path: path.to_path_buf(),
            adapter: None,
        }],
        "/mantle/store",
    )?;
    let record = records
        .first()
        .ok_or_else(|| RunError::Internal("bound foreign source digest produced no record".to_string()))?;
    if records.len() != 1 {
        return Err(RunError::Internal("bound foreign source digest produced multiple records".to_string()));
    }
    Ok(record.content_blake3.clone())
}

pub(crate) fn plan_bound_foreign_source_bundle(
    requirements: &[crate::foreign_graph_compiler::CompiledSourceRequirement],
    bindings: &[ForeignSourcePathBinding],
    store_prefix: &str,
) -> Result<SourceBundleManifest, RunError> {
    let requirements_by_payload = requirements
        .iter()
        .map(|requirement| (requirement.payload_id.as_str(), requirement))
        .collect::<BTreeMap<_, _>>();
    let mut seen = BTreeSet::new();
    let mut specs = Vec::with_capacity(bindings.len());
    for binding in bindings {
        if !requirements_by_payload.contains_key(binding.payload_id.as_str()) {
            return Err(RunError::Internal(format!(
                "foreign source binding has no plan requirement: {}",
                binding.payload_id
            )));
        }
        if !seen.insert(binding.payload_id.clone()) {
            return Err(RunError::Internal(format!(
                "foreign source binding repeats payload ID: {}",
                binding.payload_id
            )));
        }
        specs.push(SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: binding.payload_id.clone(),
            path: binding.path.clone(),
            adapter: None,
        });
    }
    if seen.len() != requirements.len() {
        return Err(RunError::Internal("foreign source bindings do not cover every plan requirement".to_string()));
    }
    let binding_by_payload =
        bindings.iter().map(|binding| (binding.payload_id.as_str(), binding)).collect::<BTreeMap<_, _>>();
    let records = canonicalize_bound_foreign_source_specs(&specs, store_prefix)?;
    let mut manifest = assemble_source_bundle(records, store_prefix)?;
    for record in &mut manifest.records {
        let requirement = requirements_by_payload.get(record.identity.as_str()).copied().ok_or_else(|| {
            RunError::Internal(format!("planned foreign source record has no requirement: {}", record.identity))
        })?;
        let binding = binding_by_payload.get(record.identity.as_str()).copied().ok_or_else(|| {
            RunError::Internal(format!("foreign source record has no path binding: {}", record.identity))
        })?;
        if requirement
            .expected_content_blake3
            .as_ref()
            .is_some_and(|expected| expected != &record.content_blake3)
        {
            return Err(RunError::Internal(format!(
                "foreign source content BLAKE3 does not match the producer binding: {}",
                record.identity
            )));
        }
        let metadata = fs::symlink_metadata(&binding.path).map_err(|error| {
            RunError::Internal(format!("reading foreign source binding {}: {error}", binding.path.display()))
        })?;
        if metadata.file_type().is_symlink() {
            return Err(RunError::Internal(format!(
                "foreign source binding root must not be a symlink: {}",
                binding.path.display()
            )));
        }
        if metadata.is_file() {
            record
                .metadata
                .insert(FOREIGN_PAYLOAD_SHAPE_METADATA_KEY.to_string(), FOREIGN_PAYLOAD_SHAPE_FLAT_FILE.to_string());
        }
        record
            .metadata
            .insert(FOREIGN_SOURCE_PAYLOAD_ID_METADATA.to_string(), requirement.payload_id.clone());
        record
            .metadata
            .insert(FOREIGN_SOURCE_DESCRIPTOR_DIGEST_METADATA.to_string(), requirement.descriptor_digest.clone());
        record
            .metadata
            .insert(FOREIGN_SOURCE_FOREIGN_PATH_METADATA.to_string(), requirement.foreign_path.clone());
        record
            .metadata
            .insert(FOREIGN_SOURCE_TARGET_PATH_METADATA.to_string(), requirement.target_path.clone());
        record.content_blake3 = digest_source_record_content(&record.kind, &record.metadata, &record.files)?;
    }
    manifest.manifest_blake3 = digest_manifest_without_digest(&manifest)?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

#[cfg(test)]
pub fn plan_source_bundle_from_derivations(
    roots: &[(String, crunch_glue::CrunchDerivation)],
    specs: &[SourceSpec],
    store_prefix: &str,
) -> Result<SourceBundleManifest, RunError> {
    let mut records = canonicalize_source_specs(specs, store_prefix)?;
    records.extend(collect_build_source_records(roots, store_prefix)?);
    assemble_source_bundle(records, store_prefix)
}

// r[impl bootstrap_inventory.offline_bootstrap_source_bundles]
pub fn plan_bootstrap_source_bundle_profile(
    input: &BootstrapSourceBundleProfileInput,
    store_prefix: &str,
) -> Result<SourceBundleManifest, RunError> {
    validate_bootstrap_profile_input(input, store_prefix)?;
    assert!(store_prefix.starts_with('/'));
    assert!(!input.mode.requires_bootstrap_sources() || !input.bootstrap_sources.is_empty());
    let provider_metadata = read_bootstrap_provider_profile_metadata(input.mode, &input.provider_manifest)?;
    validate_bootstrap_provider_kind(input.mode, &provider_metadata.provider_kind)?;
    assert_eq!(provider_metadata.provider_kind, input.mode.expected_provider_kind());
    let profile_entries = bootstrap_profile_records_capacity(input)?;
    let mut records = Vec::with_capacity(profile_entries);
    append_bootstrap_provider_records(&mut records, input, store_prefix, &provider_metadata)?;
    append_bootstrap_profile_sequence(&mut records, BootstrapProfileSequenceRequest {
        paths: &input.bootstrap_sources,
        kind: SourceRecordKind::BootstrapArchive,
        mode: input.mode,
        class: BOOTSTRAP_PROFILE_CLASS_BOOTSTRAP_SOURCE,
        store_prefix,
    })?;
    append_optional_bootstrap_profile_records(&mut records, input, store_prefix)?;
    append_lock_vendor_profile_records(&mut records, input, store_prefix)?;
    append_supplemental_profile_records(&mut records, input)?;
    append_bootstrap_profile_sequence(&mut records, BootstrapProfileSequenceRequest {
        paths: &input.proof_inputs,
        kind: SourceRecordKind::ProofInput,
        mode: input.mode,
        class: BOOTSTRAP_PROFILE_CLASS_PROOF_INPUT,
        store_prefix,
    })?;
    assert!(records.len() <= profile_entries);
    assemble_source_bundle(records, store_prefix)
}

fn bootstrap_profile_records_capacity(input: &BootstrapSourceBundleProfileInput) -> Result<usize, RunError> {
    let mut profile_entries = BOOTSTRAP_BASE_RECORD_COUNT;
    profile_entries = profile_entries
        .checked_add(input.bootstrap_sources.len())
        .ok_or_else(|| RunError::Internal("bootstrap profile record capacity overflow".to_string()))?;
    profile_entries = profile_entries
        .checked_add(input.proof_inputs.len())
        .ok_or_else(|| RunError::Internal("bootstrap profile record capacity overflow".to_string()))?;
    profile_entries = profile_entries
        .checked_add(input.supplemental_records.len())
        .ok_or_else(|| RunError::Internal("bootstrap profile record capacity overflow".to_string()))?;
    profile_entries = profile_entries
        .checked_add(usize::from(input.lock_vendor.is_some()) * 3)
        .ok_or_else(|| RunError::Internal("bootstrap profile record capacity overflow".to_string()))?;
    for is_present in [
        input.stagex_source_bundle.is_some(),
        input.mantle_source.is_some(),
        input.vendor_deps.is_some(),
        input.toolchain_source_root.is_some(),
    ] {
        if is_present {
            profile_entries = profile_entries
                .checked_add(1)
                .ok_or_else(|| RunError::Internal("bootstrap profile record capacity overflow".to_string()))?;
        }
    }
    if profile_entries > MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("bootstrap profile source count exceeds {MAX_SOURCE_RECORDS}")));
    }
    assert!(profile_entries >= BOOTSTRAP_BASE_RECORD_COUNT);
    assert!(profile_entries <= MAX_SOURCE_RECORDS);
    Ok(profile_entries)
}

fn append_supplemental_profile_records(
    records: &mut Vec<SourceRecord>,
    input: &BootstrapSourceBundleProfileInput,
) -> Result<(), RunError> {
    let initial_len = records.len();
    records
        .try_reserve(input.supplemental_records.len())
        .map_err(|error| RunError::Internal(format!("reserving supplemental profile records: {error}")))?;
    records.extend(input.supplemental_records.iter().cloned());
    assert_eq!(records.len(), initial_len.saturating_add(input.supplemental_records.len()));
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    Ok(())
}

fn append_bootstrap_provider_records(
    records: &mut Vec<SourceRecord>,
    input: &BootstrapSourceBundleProfileInput,
    store_prefix: &str,
    provider_metadata: &BootstrapProviderProfileMetadata,
) -> Result<(), RunError> {
    assert!(records.is_empty());
    let (archive_class, manifest_class) = input.mode.hydration_authority_classes();
    let archive_identity = if input.mode == BootstrapSourceBundleMode::SourceBuiltFixedPoint {
        "stagex-seed"
    } else {
        "bootstrap-provider-archive"
    };
    let manifest_identity = if input.mode == BootstrapSourceBundleMode::SourceBuiltFixedPoint {
        "stagex-lineage"
    } else {
        "bootstrap-provider-manifest"
    };
    records.push(bootstrap_profile_record(BootstrapProfileRecordRequest {
        kind: SourceRecordKind::BootstrapArchive,
        identity: archive_identity.to_string(),
        path: &input.provider_archive,
        mode: input.mode,
        class: archive_class,
        provider_metadata: None,
        store_prefix,
    })?);
    records.push(bootstrap_profile_record(BootstrapProfileRecordRequest {
        kind: SourceRecordKind::ProviderManifest,
        identity: manifest_identity.to_string(),
        path: &input.provider_manifest,
        mode: input.mode,
        class: manifest_class,
        provider_metadata: Some(provider_metadata),
        store_prefix,
    })?);
    assert_eq!(records.len(), BOOTSTRAP_BASE_RECORD_COUNT);
    Ok(())
}

fn append_bootstrap_profile_sequence(
    records: &mut Vec<SourceRecord>,
    request: BootstrapProfileSequenceRequest<'_>,
) -> Result<(), RunError> {
    let initial_records_len = records.len();
    records
        .try_reserve(request.paths.len())
        .map_err(|err| RunError::Internal(format!("reserving bootstrap profile records: {err}")))?;
    for (index, path) in request.paths.iter().enumerate() {
        records.push(bootstrap_profile_record(BootstrapProfileRecordRequest {
            kind: request.kind.clone(),
            identity: bootstrap_indexed_identity(request.class, index)?,
            path,
            mode: request.mode,
            class: request.class,
            provider_metadata: None,
            store_prefix: request.store_prefix,
        })?);
    }
    assert!(records.len() >= initial_records_len);
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    Ok(())
}

fn append_optional_bootstrap_profile_records(
    records: &mut Vec<SourceRecord>,
    input: &BootstrapSourceBundleProfileInput,
    store_prefix: &str,
) -> Result<(), RunError> {
    let initial_records_len = records.len();
    let optional_records = [
        (
            SourceRecordKind::ProofInput,
            "stagex-source-bundle",
            input.stagex_source_bundle.as_deref(),
            BOOTSTRAP_PROFILE_CLASS_STAGEX_SOURCE_BUNDLE,
        ),
        (
            SourceRecordKind::LocalPath,
            "mantle-source-tree",
            input.mantle_source.as_deref(),
            BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE,
        ),
        (
            SourceRecordKind::PackageMirror,
            "vendored-cargo-inputs",
            input.vendor_deps.as_deref(),
            BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS,
        ),
        (
            SourceRecordKind::ToolchainSourceRoot,
            "bootstrap-toolchain-source-root",
            input.toolchain_source_root.as_deref(),
            BOOTSTRAP_PROFILE_CLASS_TOOLCHAIN_SOURCE_ROOT,
        ),
    ];
    records
        .try_reserve(optional_records.len())
        .map_err(|err| RunError::Internal(format!("reserving optional bootstrap profile records: {err}")))?;
    for (kind, identity, path, class) in optional_records {
        let Some(path) = path else { continue };
        records.push(bootstrap_profile_record(BootstrapProfileRecordRequest {
            kind,
            identity: identity.to_string(),
            path,
            mode: input.mode,
            class,
            provider_metadata: None,
            store_prefix,
        })?);
    }
    assert!(records.len() >= initial_records_len);
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    Ok(())
}

fn read_lock_vendor_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, RunError> {
    let file = fs::File::open(path)
        .map_err(|error| RunError::Internal(format!("opening lock-vendor input {}: {error}", path.display())))?;
    let size = file
        .metadata()
        .map_err(|error| RunError::Internal(format!("reading lock-vendor input {} size: {error}", path.display())))?
        .len();
    if size > limit as u64 {
        return Err(RunError::Internal(format!("lock-vendor input {} exceeds {limit} bytes", path.display())));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| RunError::Internal(format!("reading lock-vendor input {}: {error}", path.display())))?;
    if bytes.len() > limit {
        return Err(RunError::Internal(format!("lock-vendor input {} grew beyond {limit} bytes", path.display())));
    }
    Ok(bytes)
}

/// Bind producer and selected lock rows, but keep the completed vendor tree
/// outside the first-class source archive. The receipt records the omitted
/// payload and the producer's content identity, not a copy of vendor files.
fn append_lock_vendor_profile_records(
    records: &mut Vec<SourceRecord>,
    input: &BootstrapSourceBundleProfileInput,
    store_prefix: &str,
) -> Result<(), RunError> {
    let Some(lock_vendor) = input.lock_vendor.as_ref() else {
        return Ok(());
    };
    let source = input
        .mantle_source
        .as_deref()
        .ok_or_else(|| RunError::Internal("lock-vendor profile is missing --mantle-source".to_string()))?;
    let lock_path = source.join("Cargo.lock");
    let lock = read_lock_vendor_bounded(&lock_path, mantle_lock_vendor_core::MAX_LOCK_BYTES as usize)?;
    let table = read_lock_vendor_bounded(
        &lock_vendor.selected_table,
        mantle_lock_vendor_core::shared_table::MAX_TABLE_BYTES as usize,
    )?;
    let parsed = mantle_lock_vendor_core::shared_table::SharedHashTable::parse(&table)
        .map_err(|error| RunError::Internal(format!("selected lock-vendor hash table: {error:?}")))?;
    let planned = mantle_lock_vendor_core::plan_cargo_vendor_with_table(
        &lock,
        mantle_lock_vendor_core::Limits::default(),
        Some(&parsed),
    )
    .map_err(|error| RunError::Internal(format!("lock-vendor Cargo.lock: {error:?}")))?;
    let selected = planned
        .selected_shared_hashes(&parsed)
        .map_err(|error| RunError::Internal(format!("selecting lock-vendor hashes: {error:?}")))?;
    if selected.render().as_bytes() != table.as_slice() {
        return Err(RunError::Internal(
            "lock-vendor profile requires canonical selected table output, not the mutable full table".to_string(),
        ));
    }
    let producer = bootstrap_profile_record(BootstrapProfileRecordRequest {
        kind: SourceRecordKind::ProofInput,
        identity: BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_PRODUCER.to_string(),
        path: &lock_vendor.producer,
        mode: input.mode,
        class: BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_PRODUCER,
        provider_metadata: None,
        store_prefix,
    })?;
    let selected_table = bootstrap_profile_record(BootstrapProfileRecordRequest {
        kind: SourceRecordKind::ProofInput,
        identity: BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_SELECTED_TABLE.to_string(),
        path: &lock_vendor.selected_table,
        mode: input.mode,
        class: BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_SELECTED_TABLE,
        provider_metadata: None,
        store_prefix,
    })?;
    validate_lock_vendor_parent_identity(
        &lock_vendor.parent_drv_path,
        &lock_vendor.canonical_plan_digest,
        store_prefix,
    )?;
    let prior = lock_vendor_tree_receipt(&lock_vendor.excluded_vendor)?;
    let completed = lock_vendor_tree_receipt(&lock_vendor.output)?;
    crate::self_build::verify_checked_vendor_freshness(source, &lock_vendor.excluded_vendor)?;
    crate::self_build::verify_checked_vendor_freshness(source, &lock_vendor.output)?;
    if prior.content_blake3 != completed.content_blake3 {
        return Err(RunError::Internal(
            "lock-vendor producer output does not match excluded vendored tree content hashes".to_string(),
        ));
    }
    let name = lock_vendor
        .output
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| RunError::Internal("lock-vendor output has no UTF-8 store basename".to_string()))?;
    let logical_path = format!("{store_prefix}/{name}");
    nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(logical_path.as_bytes(), store_prefix)
        .map_err(|error| RunError::Internal(format!("lock-vendor output must be a store path: {error}")))?;
    let mut metadata = BTreeMap::new();
    metadata.insert(RECORD_METADATA_PROFILE_MODE_KEY.to_string(), input.mode.as_str().to_string());
    metadata.insert(
        RECORD_METADATA_PROFILE_CLASS_KEY.to_string(),
        BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION.to_string(),
    );
    metadata.insert(LOCK_VENDOR_PRODUCER_IDENTITY_KEY.to_string(), producer.content_blake3.clone());
    metadata.insert(LOCK_VENDOR_SELECTED_TABLE_IDENTITY_KEY.to_string(), selected_table.content_blake3.clone());
    metadata.insert(LOCK_VENDOR_PARENT_DRV_PATH_KEY.to_string(), lock_vendor.parent_drv_path.clone());
    metadata.insert(LOCK_VENDOR_PLAN_DIGEST_KEY.to_string(), lock_vendor.canonical_plan_digest.clone());
    metadata.insert(LOCK_VENDOR_LOCK_CONTENT_KEY.to_string(), blake3::hash(&lock).to_hex().to_string());
    metadata.insert(LOCK_VENDOR_OUTPUT_STORE_PATH_KEY.to_string(), logical_path);
    metadata.insert(LOCK_VENDOR_OUTPUT_CONTENT_KEY.to_string(), completed.content_blake3);
    metadata.insert(LOCK_VENDOR_EXCLUDED_CONTENT_KEY.to_string(), prior.content_blake3);
    metadata.insert(LOCK_VENDOR_EXCLUDED_PAYLOAD_KEY.to_string(), prior.payload_bytes.to_string());
    let kind = SourceRecordKind::PackageMirror;
    let digest = digest_source_record_content(&kind, &metadata, &[])?;
    records.extend([producer, selected_table, SourceRecord {
        kind,
        identity: BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION.to_string(),
        store_prefix: None,
        adapter: None,
        metadata,
        payload_bytes: 0,
        content_blake3: digest,
        files: Vec::new(),
        store_path_attestation: None,
    }]);
    Ok(())
}

pub fn bootstrap_source_bundle_profile_report(
    manifest: &SourceBundleManifest,
    mode: BootstrapSourceBundleMode,
) -> Result<BootstrapSourceBundleProfileReport, RunError> {
    // Every caller passes a manifest that either came from `read_source_bundle`
    // (which already ran full payload validation) or from the in-process
    // planner (which computes the payload digests it embeds). Decoding and
    // re-hashing every payload again here doubled the prepare-phase cost of
    // the source-built fixed-point proof on large profiles.
    validate_manifest_with_payload_mode(manifest, ManifestPayloadValidation::StructureOnly)?;
    assert_eq!(manifest.format, SOURCE_BUNDLE_FORMAT);
    assert_eq!(manifest.non_claim, SOURCE_BUNDLE_NON_CLAIM);
    let (_, manifest_class) = mode.hydration_authority_classes();
    let provider = manifest
        .records
        .iter()
        .find(|record| {
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str) == Some(manifest_class)
        })
        .ok_or_else(|| RunError::Internal("bootstrap profile missing provider manifest record".to_string()))?;
    let provider_kind = provider
        .metadata
        .get(RECORD_METADATA_PROVIDER_KIND_KEY)
        .ok_or_else(|| RunError::Internal("bootstrap profile provider manifest missing provider kind".to_string()))?
        .clone();
    let (
        excluded_vendor_payload_bytes,
        lock_vendor_producer_identity,
        lock_vendor_parent_drv_path,
        lock_vendor_plan_digest,
    ) = if mode.is_lock_vendor() {
        let receipt = lock_vendor_acquisition_record(manifest)?;
        let payload = receipt.metadata[LOCK_VENDOR_EXCLUDED_PAYLOAD_KEY]
            .parse::<u64>()
            .map_err(|error| RunError::Internal(format!("invalid excluded vendor payload bytes: {error}")))?;
        (
            Some(payload),
            Some(receipt.metadata[LOCK_VENDOR_PRODUCER_IDENTITY_KEY].clone()),
            Some(receipt.metadata[LOCK_VENDOR_PARENT_DRV_PATH_KEY].clone()),
            Some(receipt.metadata[LOCK_VENDOR_PLAN_DIGEST_KEY].clone()),
        )
    } else {
        (None, None, None, None)
    };
    Ok(BootstrapSourceBundleProfileReport {
        format: BOOTSTRAP_SOURCE_PROFILE_FORMAT,
        mode,
        manifest_blake3: manifest.manifest_blake3.clone(),
        required_record_count: checked_u32(manifest.records.len(), "bootstrap profile record count")?,
        provider_kind,
        excluded_vendor_payload_bytes,
        lock_vendor_producer_identity,
        lock_vendor_parent_drv_path,
        lock_vendor_plan_digest,
        non_claim: BOOTSTRAP_SOURCE_PROFILE_NON_CLAIM,
    })
}

// r[impl bootstrap_inventory.source_built_mantle_fixed_point]
pub fn plan_source_built_mantle_source_refresh(
    manifest: SourceBundleManifest,
    replacement: SourceRecord,
    supplemental_records: Vec<SourceRecord>,
) -> Result<(SourceBundleManifest, MantleSourceRefreshReport), RunError> {
    plan_source_built_profile_record_refresh(
        manifest,
        replacement,
        supplemental_records,
        SourceRecordKind::LocalPath,
        BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE,
    )
}

/// Replace exactly one classified profile record while preserving every other
/// record byte-for-byte. The vendor input record is refreshed by the same
/// machinery that refreshes the Mantle source record.
pub fn plan_source_built_vendor_inputs_refresh(
    manifest: SourceBundleManifest,
    replacement: SourceRecord,
    supplemental_records: Vec<SourceRecord>,
) -> Result<(SourceBundleManifest, MantleSourceRefreshReport), RunError> {
    plan_source_built_profile_record_refresh(
        manifest,
        replacement,
        supplemental_records,
        SourceRecordKind::PackageMirror,
        BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS,
    )
}

fn plan_source_built_profile_record_refresh(
    manifest: SourceBundleManifest,
    replacement: SourceRecord,
    supplemental_records: Vec<SourceRecord>,
    kind: SourceRecordKind,
    class: &str,
) -> Result<(SourceBundleManifest, MantleSourceRefreshReport), RunError> {
    validate_source_built_refresh_profile(&manifest)?;
    let original = require_single_profile_record(&manifest, class)?.clone();
    validate_profile_record_replacement(&original, &replacement, kind, class)?;
    let input_manifest_blake3 = manifest.manifest_blake3.clone();
    let store_prefix = manifest.store_prefix.clone();
    let original_record_count = manifest.records.len();
    let preserved_record_count = original_record_count
        .checked_sub(1)
        .ok_or_else(|| RunError::Internal("source-built profile has no records to preserve".to_string()))?;
    let (records, added_record_count) = plan_source_built_refresh_records(
        manifest.records,
        &original.identity,
        replacement.clone(),
        supplemental_records,
        &store_prefix,
    )?;
    let refreshed = assemble_source_bundle(records, &store_prefix)?;
    validate_source_built_refresh_profile(&refreshed)?;
    let expected_record_count = original_record_count
        .checked_add(added_record_count)
        .ok_or_else(|| RunError::Internal("refreshed source record count overflow".to_string()))?;
    assert_eq!(refreshed.records.len(), expected_record_count);
    assert_ne!(original.content_blake3, "");
    assert_ne!(replacement.content_blake3, "");
    let report = MantleSourceRefreshReport {
        format: MANTLE_SOURCE_REFRESH_REPORT_FORMAT,
        input_manifest_blake3,
        output_manifest_blake3: refreshed.manifest_blake3.clone(),
        previous_mantle_source_blake3: original.content_blake3,
        replacement_mantle_source_blake3: replacement.content_blake3,
        preserved_record_count: checked_u32(preserved_record_count, "preserved source record count")?,
        added_record_count: checked_u32(added_record_count, "added source record count")?,
        non_claim: MANTLE_SOURCE_REFRESH_NON_CLAIM,
    };
    Ok((refreshed, report))
}

fn plan_source_built_refresh_records(
    records: Vec<SourceRecord>,
    mantle_source_identity: &str,
    replacement: SourceRecord,
    supplemental_records: Vec<SourceRecord>,
    store_prefix: &str,
) -> Result<(Vec<SourceRecord>, usize), RunError> {
    let mut replacement_count = 0usize;
    let mut refreshed = records
        .into_iter()
        .map(|record| {
            if record.identity == mantle_source_identity {
                replacement_count = replacement_count.saturating_add(1);
                replacement.clone()
            } else {
                record
            }
        })
        .collect::<Vec<_>>();
    if replacement_count != 1 {
        return Err(RunError::Internal(format!(
            "source-built profile refresh replaced {replacement_count} Mantle source records instead of one"
        )));
    }

    let mut record_indexes = refreshed
        .iter()
        .enumerate()
        .map(|(index, record)| (record.identity.clone(), index))
        .collect::<BTreeMap<_, _>>();
    let mut added_record_count = 0usize;
    for record in supplemental_records {
        validate_source_record(&record, ManifestPayloadValidation::VerifyPayloads)?;
        if record.store_prefix.as_deref().is_some_and(|prefix| prefix != store_prefix) {
            return Err(RunError::Internal(format!(
                "supplemental source record '{}' uses a different store prefix",
                record.identity
            )));
        }
        if record.metadata.contains_key(RECORD_METADATA_PROFILE_CLASS_KEY) || !source_record_is_fetcher_input(&record) {
            return Err(RunError::Internal(format!(
                "supplemental source record '{}' is not unclassified fetch-source authority",
                record.identity
            )));
        }
        if let Some(index) = record_indexes.get(&record.identity) {
            if refreshed[*index] != record {
                return Err(RunError::Internal(format!(
                    "supplemental source identity '{}' conflicts with the verified profile",
                    record.identity
                )));
            }
            continue;
        }
        if refreshed.len() >= MAX_SOURCE_RECORDS {
            return Err(RunError::Internal(format!("refreshed source record count exceeds {MAX_SOURCE_RECORDS}")));
        }
        record_indexes.insert(record.identity.clone(), refreshed.len());
        refreshed.push(record);
        added_record_count = added_record_count
            .checked_add(1)
            .ok_or_else(|| RunError::Internal("added source record count overflow".to_string()))?;
    }
    assert_eq!(refreshed.len(), record_indexes.len());
    Ok((refreshed, added_record_count))
}

fn validate_source_built_refresh_profile(manifest: &SourceBundleManifest) -> Result<(), RunError> {
    source_built_fixed_point_profile_records(manifest)?;
    for record in &manifest.records {
        if !record.metadata.contains_key(RECORD_METADATA_PROFILE_CLASS_KEY) {
            continue;
        }
        if record.metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).map(String::as_str)
            != Some(BootstrapSourceBundleMode::SourceBuiltFixedPoint.as_str())
        {
            return Err(RunError::Internal(
                "source-built profile refresh requires every classified record to use source-built-fixed-point mode"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

fn validate_profile_record_replacement(
    original: &SourceRecord,
    replacement: &SourceRecord,
    kind: SourceRecordKind,
    class: &str,
) -> Result<(), RunError> {
    validate_source_record(replacement, ManifestPayloadValidation::VerifyPayloads)?;
    if replacement.kind != original.kind
        || replacement.identity != original.identity
        || replacement.store_prefix != original.store_prefix
        || replacement.adapter != original.adapter
        || replacement.metadata != original.metadata
    {
        return Err(RunError::Internal(
            "profile record refresh replacement changes profile authority metadata".to_string(),
        ));
    }
    if replacement.files.is_empty() {
        return Err(RunError::Internal("profile record refresh replacement has no files".to_string()));
    }
    assert_eq!(replacement.kind, kind);
    assert_eq!(replacement.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str), Some(class));
    Ok(())
}

#[cfg(test)]
fn source_built_mantle_source_record(
    source_path: &Path,
    identity: &str,
    store_prefix: &str,
) -> Result<SourceRecord, RunError> {
    bootstrap_profile_record(BootstrapProfileRecordRequest {
        kind: SourceRecordKind::LocalPath,
        identity: identity.to_string(),
        path: source_path,
        mode: BootstrapSourceBundleMode::SourceBuiltFixedPoint,
        class: BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE,
        provider_metadata: None,
        store_prefix,
    })
}

pub(crate) struct SourceBuiltFixedPointProfileRecords<'a> {
    pub(crate) stagex_seed: &'a SourceRecord,
    pub(crate) stagex_lineage: &'a SourceRecord,
    pub(crate) native_source_manifest: &'a SourceRecord,
    pub(crate) stagex_source_bundle: &'a SourceRecord,
    pub(crate) mantle_source: &'a SourceRecord,
    pub(crate) vendor_inputs: &'a SourceRecord,
    pub(crate) rust_source_archive_set: &'a SourceRecord,
    pub(crate) native_source_records: Vec<&'a SourceRecord>,
}

pub(crate) fn source_built_fixed_point_profile_records(
    manifest: &SourceBundleManifest,
) -> Result<SourceBuiltFixedPointProfileRecords<'_>, RunError> {
    bootstrap_source_bundle_profile_report(manifest, BootstrapSourceBundleMode::SourceBuiltFixedPoint)?;
    let stagex_seed = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_STAGEX_SEED)?;
    let stagex_lineage = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_STAGEX_LINEAGE)?;
    let native_source_manifest = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_BOOTSTRAP_SOURCE)?;
    let stagex_source_bundle = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_STAGEX_SOURCE_BUNDLE)?;
    let mantle_source = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE)?;
    let vendor_inputs = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)?;
    let rust_source_archive_set = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_PROOF_INPUT)?;
    let native_source_records: Vec<&SourceRecord> = manifest
        .records
        .iter()
        .filter(|record| !record.metadata.contains_key(RECORD_METADATA_PROFILE_CLASS_KEY))
        .collect();
    if native_source_records.is_empty() {
        return Err(RunError::Internal(
            "source-built-fixed-point profile has no materialized native source records".to_string(),
        ));
    }
    assert!(native_source_records.iter().all(|record| !record.files.is_empty()));
    debug_assert_eq!(
        stagex_seed.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str),
        Some(BOOTSTRAP_PROFILE_CLASS_STAGEX_SEED)
    );
    Ok(SourceBuiltFixedPointProfileRecords {
        stagex_seed,
        stagex_lineage,
        native_source_manifest,
        stagex_source_bundle,
        mantle_source,
        vendor_inputs,
        rust_source_archive_set,
        native_source_records,
    })
}

fn require_single_profile_record<'a>(
    manifest: &'a SourceBundleManifest,
    class: &str,
) -> Result<&'a SourceRecord, RunError> {
    let mut matches = manifest
        .records
        .iter()
        .filter(|record| record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str) == Some(class));
    let Some(record) = matches.next() else {
        return Err(RunError::Internal(format!("source-built-fixed-point profile is missing record class {class}")));
    };
    if matches.next().is_some() {
        return Err(RunError::Internal(format!("source-built-fixed-point profile has duplicate record class {class}")));
    }
    assert!(!record.files.is_empty());
    debug_assert_eq!(record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str), Some(class));
    Ok(record)
}

#[cfg(test)]
fn export_source_bundle_from_derivations(
    roots: &[(String, crunch_glue::CrunchDerivation)],
    specs: &[SourceSpec],
    store_prefix: &str,
) -> Result<SourceBundleManifest, RunError> {
    export_source_bundle_from_derivations_with_imported(roots, specs, store_prefix, &[])
}

#[cfg(test)]
pub fn export_source_bundle_from_derivations_with_state(
    roots: &[(String, crunch_glue::CrunchDerivation)],
    specs: &[SourceSpec],
    store_prefix: &str,
    state_dir: &Path,
) -> Result<SourceBundleManifest, RunError> {
    let available_sources = read_imported_source_records(state_dir)?;
    export_source_bundle_from_derivations_with_imported(roots, specs, store_prefix, &available_sources)
}

#[cfg(test)]
pub fn export_source_bundle_from_derivations_with_connected_fetch(
    roots: &[(String, crunch_glue::CrunchDerivation)],
    specs: &[SourceSpec],
    store_prefix: &str,
    state_dir: &Path,
) -> Result<SourceBundleManifest, RunError> {
    let available_sources = read_imported_source_records(state_dir)?;
    let mut records = canonicalize_source_specs(specs, store_prefix)?;
    let expected = normalize_source_records(collect_build_source_records(roots, store_prefix)?)?;
    let mut fetch_calls = 0;
    records.extend(materialize_export_records_with_connected_fetch(&expected, &available_sources, &mut fetch_calls)?);
    assemble_source_bundle(records, store_prefix)
}

#[cfg(test)]
fn export_source_bundle_from_derivations_with_imported(
    roots: &[(String, crunch_glue::CrunchDerivation)],
    specs: &[SourceSpec],
    store_prefix: &str,
    imported_records: &[SourceRecord],
) -> Result<SourceBundleManifest, RunError> {
    let mut records = canonicalize_source_specs(specs, store_prefix)?;
    let expected = normalize_source_records(collect_build_source_records(roots, store_prefix)?)?;
    records.extend(materialize_export_records(&expected, imported_records)?);
    assemble_source_bundle(records, store_prefix)
}

#[cfg(test)]
pub fn collect_build_source_records(
    roots: &[(String, crunch_glue::CrunchDerivation)],
    store_prefix: &str,
) -> Result<Vec<SourceRecord>, RunError> {
    if !store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!("store prefix must be absolute: {store_prefix}")));
    }
    if roots.len() > MAX_DERIVED_SOURCE_WALK_NODES {
        return Err(RunError::Internal(format!(
            "derived source roots exceed {MAX_DERIVED_SOURCE_WALK_NODES} derivation nodes"
        )));
    }
    assert!(store_prefix.starts_with('/'));
    assert!(roots.len() <= MAX_DERIVED_SOURCE_WALK_NODES);
    let mut pending = Vec::with_capacity(roots.len());
    for (_, root) in roots.iter().rev() {
        pending.push(DerivationSourceWalkItem::Derivation(root));
    }
    let mut records = Vec::new();
    walk_derivation_source_records(&mut pending, store_prefix, &mut records)?;
    assert!(pending.is_empty());
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    Ok(records)
}

fn canonicalize_source_specs(specs: &[SourceSpec], store_prefix: &str) -> Result<Vec<SourceRecord>, RunError> {
    if specs.len() > MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("source record count exceeds {MAX_SOURCE_RECORDS}")));
    }
    let mut records = Vec::with_capacity(specs.len());
    for spec in specs {
        records.push(canonicalize_source_spec(spec, store_prefix)?);
    }
    Ok(records)
}

fn canonicalize_bound_foreign_source_specs(
    specs: &[SourceSpec],
    store_prefix: &str,
) -> Result<Vec<SourceRecord>, RunError> {
    if specs.len() > MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("source record count exceeds {MAX_SOURCE_RECORDS}")));
    }
    let mut records = Vec::with_capacity(specs.len());
    for spec in specs {
        records.push(source_record_from_path(SourceRecordPathRequest {
            kind: spec.kind.clone(),
            identity: spec.identity.clone(),
            path: &spec.path,
            store_prefix,
            metadata: BTreeMap::new(),
            adapter: spec.adapter.clone(),
            is_skipping_git_dir: false,
            allow_large_file_chunks: true,
            root_entry_allowlist: None,
            skip_lock_vendor_table: false,
        })?);
    }
    Ok(records)
}

pub(crate) fn assemble_source_bundle(
    records: Vec<SourceRecord>,
    store_prefix: &str,
) -> Result<SourceBundleManifest, RunError> {
    if records.is_empty() {
        return Err(RunError::Internal("source bundle requires at least one --source or --build-root".to_string()));
    }
    if records.len() > MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("source record count exceeds {MAX_SOURCE_RECORDS}")));
    }
    if !store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!("store prefix must be absolute: {store_prefix}")));
    }
    assert!(!records.is_empty());
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    let records = normalize_source_records(records)?;
    let roots = records.iter().map(|record| record.identity.clone()).collect::<Vec<_>>();
    let mut manifest = SourceBundleManifest {
        format: SOURCE_BUNDLE_FORMAT.to_string(),
        version: SOURCE_BUNDLE_VERSION,
        store_prefix: store_prefix.to_string(),
        roots,
        records,
        manifest_blake3: String::new(),
        non_claim: SOURCE_BUNDLE_NON_CLAIM.to_string(),
    };
    manifest.manifest_blake3 = digest_manifest_without_digest(&manifest)?;
    Ok(manifest)
}

fn validate_lock_vendor_parent_identity(
    parent_drv_path: &str,
    plan_digest: &str,
    store_prefix: &str,
) -> Result<(), RunError> {
    let parent = nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(
        parent_drv_path.as_bytes(),
        store_prefix,
    )
    .map_err(|error| RunError::Internal(format!("invalid lock-vendor native parent derivation path: {error}")))?;
    if !parent.name().ends_with(".drv") {
        return Err(RunError::Internal(
            "lock-vendor native parent must be a derivation path ending in .drv".to_string(),
        ));
    }
    validate_blake3_hex(Blake3HexValidation {
        value: plan_digest,
        label: "lock-vendor accepted canonical plan digest",
    })
}
fn lock_vendor_acquisition_record(manifest: &SourceBundleManifest) -> Result<&SourceRecord, RunError> {
    let mut matches = manifest.records.iter().filter(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION)
    });
    let receipt = matches
        .next()
        .ok_or_else(|| RunError::Internal("lock-vendor profile is missing acquisition receipt".to_string()))?;
    if matches.next().is_some()
        || receipt.kind != SourceRecordKind::PackageMirror
        || !receipt.files.is_empty()
        || receipt.payload_bytes != 0
    {
        return Err(RunError::Internal(
            "lock-vendor acquisition receipt is not a unique virtual package record".to_string(),
        ));
    }
    let mode = receipt
        .metadata
        .get(RECORD_METADATA_PROFILE_MODE_KEY)
        .ok_or_else(|| RunError::Internal("lock-vendor receipt has no profile mode".to_string()))
        .and_then(|value| BootstrapSourceBundleMode::parse(value))?;
    if !mode.is_lock_vendor() {
        return Err(RunError::Internal("lock-vendor receipt has wrong profile mode".to_string()));
    }
    let parent = receipt
        .metadata
        .get(LOCK_VENDOR_PARENT_DRV_PATH_KEY)
        .ok_or_else(|| RunError::Internal("lock-vendor receipt has no admitted parent derivation".to_string()))?;
    let digest = receipt
        .metadata
        .get(LOCK_VENDOR_PLAN_DIGEST_KEY)
        .ok_or_else(|| RunError::Internal("lock-vendor receipt has no admitted canonical plan digest".to_string()))?;
    validate_lock_vendor_parent_identity(parent, digest, &manifest.store_prefix)?;
    for (class, key) in [
        (BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_PRODUCER, LOCK_VENDOR_PRODUCER_IDENTITY_KEY),
        (BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_SELECTED_TABLE, LOCK_VENDOR_SELECTED_TABLE_IDENTITY_KEY),
    ] {
        let index = unique_hydration_record_index(manifest, class, SourceRecordKind::ProofInput)?;
        let input = &manifest.records[index];
        if input.files.is_empty()
            || input.metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).map(String::as_str) != Some(mode.as_str())
            || receipt.metadata.get(key) != Some(&input.content_blake3)
        {
            return Err(RunError::Internal(format!("lock-vendor {class} identity differs from acquisition receipt")));
        }
    }
    let logical = receipt
        .metadata
        .get(LOCK_VENDOR_OUTPUT_STORE_PATH_KEY)
        .ok_or_else(|| RunError::Internal("lock-vendor receipt has no output store path".to_string()))?;
    nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(
        logical.as_bytes(),
        &manifest.store_prefix,
    )
    .map_err(|error| RunError::Internal(format!("lock-vendor receipt output is not a store path: {error}")))?;
    for key in [
        LOCK_VENDOR_OUTPUT_CONTENT_KEY,
        LOCK_VENDOR_EXCLUDED_CONTENT_KEY,
        LOCK_VENDOR_LOCK_CONTENT_KEY,
    ] {
        let value = receipt
            .metadata
            .get(key)
            .ok_or_else(|| RunError::Internal(format!("lock-vendor receipt missing {key}")))?;
        validate_blake3_hex(Blake3HexValidation {
            value,
            label: "lock-vendor tree content BLAKE3",
        })?;
    }
    receipt
        .metadata
        .get(LOCK_VENDOR_EXCLUDED_PAYLOAD_KEY)
        .ok_or_else(|| RunError::Internal("lock-vendor receipt missing excluded payload bytes".to_string()))?
        .parse::<u64>()
        .map_err(|error| RunError::Internal(format!("invalid excluded payload byte count: {error}")))?;
    if receipt.metadata[LOCK_VENDOR_OUTPUT_CONTENT_KEY] != receipt.metadata[LOCK_VENDOR_EXCLUDED_CONTENT_KEY] {
        return Err(RunError::Internal("lock-vendor output differs from excluded tree content identity".to_string()));
    }
    Ok(receipt)
}

fn plan_self_build_hydration(
    manifest: &SourceBundleManifest,
    expected_manifest_blake3: &str,
) -> Result<SelfBuildHydrationPlan, RunError> {
    validate_manifest(manifest)?;
    validate_blake3_hex(Blake3HexValidation {
        value: expected_manifest_blake3,
        label: "expected source bundle manifest BLAKE3",
    })?;
    if manifest.manifest_blake3 != expected_manifest_blake3 {
        return Err(RunError::Internal(format!(
            "source bundle manifest BLAKE3 mismatch: expected {expected_manifest_blake3}, got {}",
            manifest.manifest_blake3
        )));
    }
    let vendor_record_index =
        unique_hydration_record_index(manifest, BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS, SourceRecordKind::PackageMirror)?;
    let mode = hydration_mode_from_vendor_record(manifest, vendor_record_index)?;
    let (archive_class, manifest_class) = mode.hydration_authority_classes();
    let provider_archive_record_index =
        unique_hydration_record_index(manifest, archive_class, SourceRecordKind::BootstrapArchive)?;
    let provider_manifest_record_index =
        unique_hydration_record_index(manifest, manifest_class, SourceRecordKind::ProviderManifest)?;
    let plan = SelfBuildHydrationPlan {
        vendor_record_index,
        provider_archive_record_index,
        provider_manifest_record_index,
    };
    validate_hydration_profile_linkage(manifest, &plan)?;
    assert!(plan.vendor_record_index < manifest.records.len());
    assert!(plan.provider_archive_record_index < manifest.records.len());
    Ok(plan)
}

fn unique_hydration_record_index(
    manifest: &SourceBundleManifest,
    profile_class: &str,
    expected_kind: SourceRecordKind,
) -> Result<usize, RunError> {
    let matches = manifest
        .records
        .iter()
        .enumerate()
        .filter(|(_, record)| {
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str) == Some(profile_class)
        })
        .collect::<Vec<_>>();
    if matches.len() != REQUIRED_HYDRATION_RECORD_COUNT_PER_CLASS {
        return Err(RunError::Internal(format!(
            "self-build hydration requires exactly one {profile_class} record; found {}",
            matches.len()
        )));
    }
    let (index, record) = matches[0];
    if record.kind != expected_kind {
        return Err(RunError::Internal(format!(
            "self-build hydration {profile_class} record has wrong source kind: {:?}",
            record.kind
        )));
    }
    if record.files.is_empty() {
        return Err(RunError::Internal(format!(
            "self-build hydration {profile_class} record has no materialized payload"
        )));
    }
    assert!(index < manifest.records.len());
    assert!(!record.files.is_empty());
    Ok(index)
}

fn hydration_mode_from_vendor_record(
    manifest: &SourceBundleManifest,
    vendor_record_index: usize,
) -> Result<BootstrapSourceBundleMode, RunError> {
    let mode_text = manifest.records[vendor_record_index]
        .metadata
        .get(RECORD_METADATA_PROFILE_MODE_KEY)
        .ok_or_else(|| RunError::Internal("self-build hydration vendor record is missing profile mode".to_string()))?;
    let mode = BootstrapSourceBundleMode::parse(mode_text)?;
    assert!(vendor_record_index < manifest.records.len());
    assert_eq!(mode.as_str(), mode_text);
    Ok(mode)
}

fn validate_hydration_profile_linkage(
    manifest: &SourceBundleManifest,
    plan: &SelfBuildHydrationPlan,
) -> Result<(), RunError> {
    let records = [
        &manifest.records[plan.vendor_record_index],
        &manifest.records[plan.provider_archive_record_index],
        &manifest.records[plan.provider_manifest_record_index],
    ];
    let mode = hydration_mode_from_vendor_record(manifest, plan.vendor_record_index)?;
    if !matches!(
        mode,
        BootstrapSourceBundleMode::LegacySeed
            | BootstrapSourceBundleMode::SelfBuildProof
            | BootstrapSourceBundleMode::FreshCloneInputs
            | BootstrapSourceBundleMode::FreshCloneFixedPoint
            | BootstrapSourceBundleMode::SourceBuiltFixedPoint
    ) {
        return Err(RunError::Internal(format!("self-build hydration does not accept profile mode {}", mode.as_str())));
    }
    for record in records {
        if record.metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).map(String::as_str) != Some(mode.as_str()) {
            return Err(RunError::Internal(
                "self-build hydration profile records do not share one profile mode".to_string(),
            ));
        }
    }
    let provider_kind = manifest.records[plan.provider_manifest_record_index]
        .metadata
        .get(RECORD_METADATA_PROVIDER_KIND_KEY)
        .ok_or_else(|| {
            RunError::Internal("self-build hydration provider manifest is missing provider kind".to_string())
        })?;
    validate_bootstrap_provider_kind(mode, provider_kind)?;
    assert_eq!(records.len(), REQUIRED_HYDRATION_RECORD_CLASS_COUNT);
    assert!(records.iter().all(|record| !record.files.is_empty()));
    Ok(())
}

pub fn plan_report(manifest: &SourceBundleManifest) -> Result<SourceBundlePlanReport, RunError> {
    validate_manifest(manifest)?;
    Ok(SourceBundlePlanReport {
        format: SOURCE_BUNDLE_FORMAT,
        store_prefix: manifest.store_prefix.clone(),
        record_count: checked_u32(manifest.records.len(), "source record count")?,
        payload_bytes: manifest.records.iter().map(|record| record.payload_bytes).sum(),
        ready_class: SourceReadiness::Ready,
        records: manifest.records.iter().map(summary_for_record).collect::<Result<Vec<_>, _>>()?,
        non_claim: SOURCE_BUNDLE_NON_CLAIM,
    })
}

pub fn write_source_bundle(path: &Path, manifest: &SourceBundleManifest) -> Result<(), RunError> {
    validate_manifest(manifest)?;
    let file = fs::File::create(path)
        .map_err(|error| RunError::Internal(format!("creating source bundle {}: {error}", path.display())))?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, manifest)
        .map_err(|error| RunError::Internal(format!("serializing source bundle: {error}")))?;
    writer
        .write_all(b"\n")
        .map_err(|error| RunError::Internal(format!("writing source bundle {}: {error}", path.display())))?;
    writer
        .flush()
        .map_err(|error| RunError::Internal(format!("flushing source bundle {}: {error}", path.display())))?;
    assert!(path.is_file());
    debug_assert!(fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0));
    Ok(())
}

fn write_source_bundle_no_replace(path: &Path, manifest: &SourceBundleManifest) -> Result<(), RunError> {
    validate_manifest(manifest)?;
    let parent = path.parent().filter(|candidate| !candidate.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let stage = path.with_extension(SOURCE_REFRESH_TEMP_FILE_EXTENSION);
    if stage == path {
        return Err(RunError::Internal("source bundle output and staging paths must differ".to_string()));
    }
    let file =
        fs::OpenOptions::new().write(true).create_new(true).open(&stage).map_err(|error| {
            RunError::Internal(format!("creating source bundle stage {}: {error}", stage.display()))
        })?;
    let write_result = (|| -> Result<(), RunError> {
        let mut writer = BufWriter::new(file);
        serde_json::to_writer_pretty(&mut writer, manifest)
            .map_err(|error| RunError::Internal(format!("serializing source bundle: {error}")))?;
        writer
            .write_all(b"\n")
            .map_err(|error| RunError::Internal(format!("writing source bundle stage {}: {error}", stage.display())))?;
        writer.flush().map_err(|error| {
            RunError::Internal(format!("flushing source bundle stage {}: {error}", stage.display()))
        })?;
        writer
            .get_ref()
            .sync_all()
            .map_err(|error| RunError::Internal(format!("syncing source bundle stage {}: {error}", stage.display())))?;
        drop(writer);
        crate::linux_rename::rename_path_no_replace(&stage, path).map_err(|error| {
            RunError::Internal(format!("publishing source bundle {} without replacement: {error}", path.display()))
        })?;
        fs::File::open(parent).and_then(|directory| directory.sync_all()).map_err(|error| {
            RunError::Internal(format!("syncing source bundle parent {}: {error}", parent.display()))
        })?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&stage);
    }
    write_result
}

pub fn read_source_bundle(path: &Path) -> Result<SourceBundleManifest, RunError> {
    read_source_bundle_with_records_dir(path).map(|(manifest, _)| manifest)
}

pub(crate) fn read_source_bundle_with_records_dir(
    path: &Path,
) -> Result<(SourceBundleManifest, Option<PathBuf>), RunError> {
    let file = fs::File::open(path)
        .map_err(|error| RunError::Internal(format!("reading source bundle {}: {error}", path.display())))?;
    let bytes = file
        .metadata()
        .map_err(|error| RunError::Internal(format!("reading source bundle {} metadata: {error}", path.display())))?
        .len();
    if bytes > mantle_application_contract::MAX_SOURCE_BUNDLE_EFFECT_BYTES {
        return Err(RunError::Internal(format!(
            "source bundle {} exceeds admitted {} byte read bound",
            path.display(),
            mantle_application_contract::MAX_SOURCE_BUNDLE_EFFECT_BYTES
        )));
    }
    let raw = fs::read(path)
        .map_err(|error| RunError::Internal(format!("reading source bundle {}: {error}", path.display())))?;
    #[derive(Deserialize)]
    struct FormatHeader {
        format: String,
    }
    let header: FormatHeader = serde_json::from_slice(&raw)
        .map_err(|error| RunError::Internal(format!("parsing source bundle {}: {error}", path.display())))?;
    if header.format == SOURCE_BUNDLE_REF_FORMAT {
        let ref_manifest: SourceBundleRefManifest = serde_json::from_slice(&raw).map_err(|error| {
            RunError::Internal(format!("parsing referenced source bundle {}: {error}", path.display()))
        })?;
        let records_dir = resolve_records_dir_for_manifest(path, &ref_manifest.records_dir)?;
        let manifest = hydrate_referenced_manifest(&ref_manifest, &records_dir)?;
        return Ok((manifest, Some(records_dir)));
    }
    let manifest: SourceBundleManifest = serde_json::from_slice(&raw)
        .map_err(|error| RunError::Internal(format!("parsing source bundle {}: {error}", path.display())))?;
    validate_manifest(&manifest)?;
    Ok((manifest, None))
}

fn resolve_records_dir_for_manifest(manifest_path: &Path, records_dir: &str) -> Result<PathBuf, RunError> {
    if records_dir.trim().is_empty() {
        return Err(RunError::Internal("referenced source bundle records_dir must not be empty".to_string()));
    }
    let candidate = Path::new(records_dir);
    if candidate.is_absolute() {
        return Ok(candidate.to_path_buf());
    }
    let parent = manifest_path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    Ok(parent.join(candidate))
}

fn hydrate_referenced_manifest(
    ref_manifest: &SourceBundleRefManifest,
    records_dir: &Path,
) -> Result<SourceBundleManifest, RunError> {
    if ref_manifest.format != SOURCE_BUNDLE_REF_FORMAT
        || ref_manifest.version != SOURCE_BUNDLE_VERSION
        || !ref_manifest.store_prefix.starts_with('/')
        || ref_manifest.non_claim != SOURCE_BUNDLE_NON_CLAIM
        || ref_manifest.records.len() > MAX_SOURCE_RECORDS
    {
        return Err(RunError::Internal("referenced source bundle header is invalid".to_string()));
    }
    let mut records = Vec::with_capacity(ref_manifest.records.len());
    for record_ref in &ref_manifest.records {
        validate_blake3_hex(Blake3HexValidation {
            value: &record_ref.content_blake3,
            label: "referenced source record content_blake3",
        })?;
        let record_path = records_dir.join(format!("{}.json", record_ref.content_blake3));
        let record = read_record(&record_path).map_err(|error| {
            RunError::Internal(format!(
                "reading referenced source record {} ({}): {error}",
                record_ref.identity,
                record_path.display()
            ))
        })?;
        let is_metadata_match = record.kind == record_ref.kind
            && record.identity == record_ref.identity
            && record.store_prefix == record_ref.store_prefix
            && record.adapter == record_ref.adapter
            && record.metadata == record_ref.metadata
            && record.payload_bytes == record_ref.payload_bytes
            && record.content_blake3 == record_ref.content_blake3
            && record.store_path_attestation == record_ref.store_path_attestation;
        if !is_metadata_match {
            return Err(RunError::Internal(format!(
                "referenced source record {} does not match manifest reference metadata",
                record_ref.identity
            )));
        }
        records.push(record);
    }
    let manifest = SourceBundleManifest {
        format: SOURCE_BUNDLE_FORMAT.to_string(),
        version: ref_manifest.version,
        store_prefix: ref_manifest.store_prefix.clone(),
        roots: ref_manifest.roots.clone(),
        records,
        manifest_blake3: ref_manifest.manifest_blake3.clone(),
        non_claim: ref_manifest.non_claim.clone(),
    };
    validate_manifest(&manifest)?;
    Ok(manifest)
}

pub(crate) fn write_referenced_source_bundle(
    path: &Path,
    records_dir: &Path,
    manifest: &SourceBundleManifest,
    replace: bool,
) -> Result<SharedStoreWriteStats, RunError> {
    validate_manifest(manifest)?;
    fs::create_dir_all(records_dir).map_err(|error| {
        RunError::Internal(format!("creating shared source records dir {}: {error}", records_dir.display()))
    })?;
    let mut stats = SharedStoreWriteStats::default();
    for record in &manifest.records {
        let target = records_dir.join(format!("{}.json", record.content_blake3));
        if target.exists() {
            let existing = read_record(&target)?;
            if &existing != record {
                return Err(RunError::Internal(format!("shared source record conflict for {}", record.content_blake3)));
            }
            let len = fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
            stats.bytes_shared = stats.bytes_shared.saturating_add(len);
        } else {
            write_record_atomically(&target, record)?;
            let len = fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
            stats.bytes_written = stats.bytes_written.saturating_add(len);
        }
    }
    let refs = build_source_record_refs(manifest);
    let parent = path.parent().filter(|candidate| !candidate.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|error| RunError::Internal(format!("creating referenced bundle dir {}: {error}", parent.display())))?;
    let records_dir_str = relative_records_dir(parent, records_dir);
    let ref_manifest = SourceBundleRefManifest {
        format: SOURCE_BUNDLE_REF_FORMAT.to_string(),
        version: manifest.version,
        store_prefix: manifest.store_prefix.clone(),
        roots: manifest.roots.clone(),
        records_dir: records_dir_str,
        records: refs,
        manifest_blake3: manifest.manifest_blake3.clone(),
        non_claim: manifest.non_claim.clone(),
    };
    if replace {
        write_json_atomically(path, &ref_manifest, "referenced source bundle")?;
    } else {
        write_json_no_replace(path, &ref_manifest, "referenced source bundle")?;
    }
    let manifest_len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    stats.bytes_written = stats.bytes_written.saturating_add(manifest_len);
    Ok(stats)
}

fn relative_records_dir(manifest_parent: &Path, records_dir: &Path) -> String {
    let parent_abs = fs::canonicalize(manifest_parent).unwrap_or_else(|_| manifest_parent.to_path_buf());
    let records_abs = fs::canonicalize(records_dir).unwrap_or_else(|_| records_dir.to_path_buf());
    let parent_parts: Vec<_> = parent_abs.components().collect();
    let records_parts: Vec<_> = records_abs.components().collect();
    let mut common = 0usize;
    while common < parent_parts.len() && common < records_parts.len() && parent_parts[common] == records_parts[common] {
        common += 1;
    }
    if common >= 2 || (parent_abs == records_abs) {
        let mut rel = PathBuf::new();
        for _ in common..parent_parts.len() {
            rel.push("..");
        }
        for part in &records_parts[common..] {
            rel.push(part.as_os_str());
        }
        if rel.as_os_str().is_empty() {
            return ".".to_string();
        }
        return rel.to_string_lossy().into_owned();
    }
    records_dir.to_string_lossy().into_owned()
}

pub fn import_source_bundle(
    manifest: &SourceBundleManifest,
    state_dir: &Path,
    pin: bool,
) -> Result<SourceBundleImportReport, RunError> {
    import_source_bundle_shared(manifest, state_dir, pin, None).map(|(report, _)| report)
}

pub(crate) fn import_source_bundle_shared(
    manifest: &SourceBundleManifest,
    state_dir: &Path,
    pin: bool,
    shared_records_dir: Option<&Path>,
) -> Result<(SourceBundleImportReport, SharedStoreWriteStats), RunError> {
    validate_manifest(manifest)?;
    assert!(manifest.records.len() <= MAX_SOURCE_RECORDS);
    assert_eq!(manifest.non_claim, SOURCE_BUNDLE_NON_CLAIM);
    let records_dir = source_records_dir(state_dir);
    // Decide the complete batch before creating directories, records, or pins.
    // A conflict late in the bundle must not publish an earlier addition.
    let mut identities = BTreeMap::new();
    let plans = manifest
        .records
        .iter()
        .map(|record| {
            if let Some(previous) = identities.insert(&record.content_blake3, record)
                && previous != record
            {
                return Err(RunError::Internal(format!(
                    "source record identity conflict within bundle for {}",
                    record.content_blake3
                )));
            }
            let target = records_dir.join(format!("{}.json", record.content_blake3));
            let outcome = crate::source_observation::plan_record_ingest(&target, record)?;
            Ok((target, outcome, summary_for_record(record)?))
        })
        .collect::<Result<Vec<_>, RunError>>()?;
    if pin {
        validate_existing_source_pin(state_dir, manifest)?;
    }
    let mut written_records_len = 0u32;
    let mut skipped_present_records_len = 0u32;
    let mut stats = SharedStoreWriteStats::default();
    let mut summaries = Vec::with_capacity(manifest.records.len());
    for (record, (target, outcome, summary)) in manifest.records.iter().zip(plans) {
        match outcome {
            crate::source_observation::RecordIngestOutcome::ReuseIdentical => {
                skipped_present_records_len = skipped_present_records_len
                    .checked_add(1)
                    .ok_or_else(|| RunError::Internal("present source record count overflow".to_string()))?;
                let len = fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
                stats.bytes_shared = stats.bytes_shared.saturating_add(len);
            }
            crate::source_observation::RecordIngestOutcome::Add => {
                fs::create_dir_all(&records_dir).map_err(|err| {
                    RunError::Internal(format!("creating source records dir {}: {err}", records_dir.display()))
                })?;
                let is_linked = try_link_shared_source_record(shared_records_dir, &target, record, &mut stats)?;
                if !is_linked {
                    write_record_atomically(&target, record)?;
                    let len = fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
                    stats.bytes_written = stats.bytes_written.saturating_add(len);
                }
                written_records_len = written_records_len
                    .checked_add(1)
                    .ok_or_else(|| RunError::Internal("imported source record count overflow".to_string()))?;
            }
        }
        summaries.push(summary);
    }
    if pin {
        let pin_bytes = write_pin_atomically(state_dir, manifest)?;
        stats.bytes_written = stats.bytes_written.saturating_add(pin_bytes);
    }
    assert_eq!(summaries.len(), manifest.records.len());
    Ok((
        SourceBundleImportReport {
            imported_count: written_records_len,
            skipped_present_count: skipped_present_records_len,
            pinned: pin,
            manifest_blake3: manifest.manifest_blake3.clone(),
            records: summaries,
            non_claim: SOURCE_BUNDLE_NON_CLAIM,
        },
        stats,
    ))
}

fn try_link_shared_source_record(
    shared_records_dir: Option<&Path>,
    target: &Path,
    record: &SourceRecord,
    stats: &mut SharedStoreWriteStats,
) -> Result<bool, RunError> {
    debug_assert!(!record.content_blake3.is_empty());
    let Some(shared_dir) = shared_records_dir else {
        return Ok(false);
    };
    let shared_record = shared_dir.join(format!("{}.json", record.content_blake3));
    if !shared_record.exists() {
        return Ok(false);
    }
    let verified = read_record(&shared_record)?;
    if &verified != record {
        return Err(RunError::Internal(format!(
            "shared source record {} conflicts with import manifest",
            record.content_blake3
        )));
    }
    if fs::hard_link(&shared_record, target).is_err() {
        return Ok(false);
    }
    let len = fs::metadata(target).map(|m| m.len()).unwrap_or(0);
    stats.bytes_shared = stats.bytes_shared.saturating_add(len);
    debug_assert!(target.exists());
    Ok(true)
}

// r[impl bootstrap_inventory.fresh_clone_source_hydration]
pub fn hydrate_self_build_source_bundle(
    manifest: &SourceBundleManifest,
    expected_manifest_blake3: &str,
    checkout: &Path,
    state_dir: &Path,
) -> Result<SelfBuildHydrationReport, RunError> {
    let plan = plan_self_build_hydration(manifest, expected_manifest_blake3)?;
    let checkout = fs::canonicalize(checkout).map_err(|err| {
        RunError::Internal(format!("canonicalizing hydration checkout {}: {err}", checkout.display()))
    })?;
    if !checkout.is_dir() {
        return Err(RunError::Internal(format!("hydration checkout is not a directory: {}", checkout.display())));
    }
    let vendor_destination = checkout.join(VENDOR_DEPS_DIR_NAME);
    if vendor_destination.exists() {
        return Err(RunError::Internal(format!(
            "self-build hydration refuses to replace existing {}",
            vendor_destination.display()
        )));
    }
    validate_existing_source_state_for_hydration(manifest, state_dir)?;
    let staging = prepare_hydrated_vendor(&checkout, &manifest.records[plan.vendor_record_index])?;
    publish_hydrated_vendor(staging.path(), &vendor_destination)?;
    let import_report = match import_source_bundle(manifest, state_dir, true) {
        Ok(report) => report,
        Err(error) => return rollback_hydrated_vendor(&vendor_destination, error),
    };
    assert!(vendor_destination.is_dir());
    assert!(import_report.pinned);
    Ok(SelfBuildHydrationReport {
        format: SELF_BUILD_HYDRATION_REPORT_FORMAT,
        manifest_blake3: manifest.manifest_blake3.clone(),
        vendor_content_blake3: manifest.records[plan.vendor_record_index].content_blake3.clone(),
        provider_archive_content_blake3: manifest.records[plan.provider_archive_record_index].content_blake3.clone(),
        imported_record_count: import_report.imported_count,
        existing_record_count: import_report.skipped_present_count,
        pinned: import_report.pinned,
        non_claim: SOURCE_BUNDLE_NON_CLAIM,
    })
}

/// Hydrate an excluded vendor tree from the separately realized producer
/// output. The source manifest carries only its bounded content receipt, so
/// no vendored package bytes are copied into a first-class source archive.
pub fn hydrate_lock_vendor_source_bundle(
    manifest: &SourceBundleManifest,
    expected_manifest_blake3: &str,
    checkout: &Path,
    state_dir: &Path,
    producer_output: &Path,
    parent_drv_path: &str,
    canonical_plan_digest: &str,
) -> Result<SelfBuildHydrationReport, RunError> {
    validate_manifest(manifest)?;
    validate_blake3_hex(Blake3HexValidation {
        value: expected_manifest_blake3,
        label: "expected source bundle manifest BLAKE3",
    })?;
    if manifest.manifest_blake3 != expected_manifest_blake3 {
        return Err(RunError::Internal("lock-vendor hydration source manifest identity mismatch".to_string()));
    }
    let receipt = lock_vendor_acquisition_record(manifest)?;
    validate_lock_vendor_parent_identity(parent_drv_path, canonical_plan_digest, &manifest.store_prefix)?;
    if receipt.metadata[LOCK_VENDOR_PARENT_DRV_PATH_KEY] != parent_drv_path
        || receipt.metadata[LOCK_VENDOR_PLAN_DIGEST_KEY] != canonical_plan_digest
    {
        return Err(RunError::Internal(
            "lock-vendor hydration parent derivation or accepted plan digest differs from acquisition receipt"
                .to_string(),
        ));
    }
    if manifest.records.iter().any(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)
    }) {
        return Err(RunError::Internal("lock-vendor hydration cannot also embed a vendor tree record".to_string()));
    }
    let mode = BootstrapSourceBundleMode::parse(&receipt.metadata[RECORD_METADATA_PROFILE_MODE_KEY])?;
    let (archive_class, manifest_class) = mode.hydration_authority_classes();
    let archive_index = unique_hydration_record_index(manifest, archive_class, SourceRecordKind::BootstrapArchive)?;
    let manifest_index = unique_hydration_record_index(manifest, manifest_class, SourceRecordKind::ProviderManifest)?;
    for index in [archive_index, manifest_index] {
        if manifest.records[index].metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).map(String::as_str)
            != Some(mode.as_str())
        {
            return Err(RunError::Internal(
                "lock-vendor hydration provider mode differs from producer receipt".to_string(),
            ));
        }
    }
    let provider_kind =
        manifest.records[manifest_index].metadata.get(RECORD_METADATA_PROVIDER_KIND_KEY).ok_or_else(|| {
            RunError::Internal("lock-vendor hydration provider manifest is missing provider kind".to_string())
        })?;
    validate_bootstrap_provider_kind(mode, provider_kind)?;
    if manifest.records[archive_index].files.is_empty() || manifest.records[manifest_index].files.is_empty() {
        return Err(RunError::Internal(
            "lock-vendor hydration requires materialized provider authority inputs".to_string(),
        ));
    }
    let checkout = fs::canonicalize(checkout).map_err(|error| {
        RunError::Internal(format!("canonicalizing lock-vendor checkout {}: {error}", checkout.display()))
    })?;
    if !checkout.is_dir() {
        return Err(RunError::Internal("lock-vendor hydration checkout is not a directory".to_string()));
    }
    let destination = checkout.join(VENDOR_DEPS_DIR_NAME);
    if destination.exists() {
        return Err(RunError::Internal(format!("lock-vendor hydration refuses existing {}", destination.display())));
    }
    let expected_output = &receipt.metadata[LOCK_VENDOR_OUTPUT_STORE_PATH_KEY];
    let actual_name = producer_output.file_name().and_then(|name| name.to_str());
    if actual_name != expected_output.rsplit('/').next() {
        return Err(RunError::Internal(format!(
            "missing lock-vendor materialization step: producer output path differs from {expected_output}"
        )));
    }
    let lock =
        read_lock_vendor_bounded(&checkout.join("Cargo.lock"), mantle_lock_vendor_core::MAX_LOCK_BYTES as usize)?;
    if blake3::hash(&lock).to_hex().as_str() != receipt.metadata[LOCK_VENDOR_LOCK_CONTENT_KEY] {
        return Err(RunError::Internal(
            "lock-vendor hydration checkout Cargo.lock differs from selected producer input".to_string(),
        ));
    }
    let expected = &receipt.metadata[LOCK_VENDOR_OUTPUT_CONTENT_KEY];
    let measured = lock_vendor_tree_receipt(producer_output)?;
    if &measured.content_blake3 != expected
        || measured.payload_bytes
            != receipt.metadata[LOCK_VENDOR_EXCLUDED_PAYLOAD_KEY]
                .parse::<u64>()
                .map_err(|error| RunError::Internal(format!("invalid excluded payload size: {error}")))?
    {
        return Err(RunError::Internal(format!(
            "lock-vendor producer output content or excluded payload size mismatch: {expected_output}"
        )));
    }
    validate_existing_source_state_for_hydration(manifest, state_dir)?;
    let staging = tempfile::Builder::new()
        .prefix(HYDRATION_STAGING_PREFIX)
        .tempdir_in(&checkout)
        .map_err(|error| RunError::Internal(format!("creating lock-vendor hydration staging: {error}")))?;
    let cargo_dir = staging.path().join(".cargo");
    fs::create_dir(&cargo_dir)
        .map_err(|error| RunError::Internal(format!("creating lock-vendor staged Cargo config: {error}")))?;
    copy_hydration_input(&checkout.join("Cargo.lock"), &staging.path().join("Cargo.lock"))?;
    copy_hydration_input(&checkout.join(".cargo/vendor-config.toml"), &cargo_dir.join("vendor-config.toml"))?;
    let staged_vendor = staging.path().join(VENDOR_DEPS_DIR_NAME);
    copy_lock_vendor_tree(producer_output, &staged_vendor)?;
    crate::self_build::require_checked_vendor_inputs(staging.path())?;
    if lock_vendor_tree_receipt(&staged_vendor)? != measured {
        return Err(RunError::Internal(
            "lock-vendor hydrated output changed during per-artifact verification".to_string(),
        ));
    }
    publish_hydrated_vendor(staging.path(), &destination)?;
    let import = match import_source_bundle(manifest, state_dir, true) {
        Ok(report) => report,
        Err(error) => return rollback_hydrated_vendor(&destination, error),
    };
    if lock_vendor_tree_receipt(&destination)? != measured {
        return rollback_hydrated_vendor(
            &destination,
            RunError::Internal("lock-vendor published vendor tree failed readback verification".to_string()),
        );
    }
    Ok(SelfBuildHydrationReport {
        format: SELF_BUILD_HYDRATION_REPORT_FORMAT,
        manifest_blake3: manifest.manifest_blake3.clone(),
        vendor_content_blake3: measured.content_blake3,
        provider_archive_content_blake3: manifest.records[archive_index].content_blake3.clone(),
        imported_record_count: import.imported_count,
        existing_record_count: import.skipped_present_count,
        pinned: import.pinned,
        non_claim: SOURCE_BUNDLE_NON_CLAIM,
    })
}

fn validate_existing_source_state_for_hydration(
    manifest: &SourceBundleManifest,
    state_dir: &Path,
) -> Result<(), RunError> {
    for record in &manifest.records {
        let target = source_records_dir(state_dir).join(format!("{}.json", record.content_blake3));
        if target.exists() && read_record(&target)? != *record {
            return Err(RunError::Internal(format!(
                "existing source state conflicts with hydration record {}",
                record.identity
            )));
        }
    }
    let pin_path = source_pins_dir(state_dir).join(format!("{}.json", manifest.manifest_blake3));
    if pin_path.exists() && read_source_bundle(&pin_path)? != *manifest {
        return Err(RunError::Internal("existing source pin conflicts with self-build hydration manifest".to_string()));
    }
    Ok(())
}

fn prepare_hydrated_vendor(checkout: &Path, vendor_record: &SourceRecord) -> Result<tempfile::TempDir, RunError> {
    assert!(checkout.is_dir());
    assert_eq!(vendor_record.kind, SourceRecordKind::PackageMirror);
    let staging = tempfile::Builder::new()
        .prefix(HYDRATION_STAGING_PREFIX)
        .tempdir_in(checkout)
        .map_err(|err| RunError::Internal(format!("creating vendor hydration staging root: {err}")))?;
    let cargo_dir = staging.path().join(".cargo");
    fs::create_dir(&cargo_dir)
        .map_err(|err| RunError::Internal(format!("creating hydration Cargo config dir: {err}")))?;
    copy_hydration_input(&checkout.join("Cargo.lock"), &staging.path().join("Cargo.lock"))?;
    copy_hydration_input(&checkout.join(".cargo").join("vendor-config.toml"), &cargo_dir.join("vendor-config.toml"))?;
    materialize_source_record_payload(vendor_record, &staging.path().join(VENDOR_DEPS_DIR_NAME))?;
    crate::self_build::require_checked_vendor_inputs(staging.path())?;
    assert!(staging.path().join(VENDOR_DEPS_DIR_NAME).is_dir());
    Ok(staging)
}

fn copy_hydration_input(source: &Path, destination: &Path) -> Result<(), RunError> {
    if !source.is_file() {
        return Err(RunError::Internal(format!("self-build hydration input is missing: {}", source.display())));
    }
    fs::copy(source, destination)
        .map_err(|err| RunError::Internal(format!("copying hydration input {}: {err}", source.display())))?;
    Ok(())
}

fn publish_hydrated_vendor(staging_root: &Path, destination: &Path) -> Result<(), RunError> {
    let staged_vendor = staging_root.join(VENDOR_DEPS_DIR_NAME);
    assert!(staged_vendor.is_dir());
    assert!(!destination.as_os_str().is_empty());
    crate::linux_rename::rename_path_no_replace(&staged_vendor, destination).map_err(|err| {
        RunError::Internal(format!(
            "publishing hydrated vendor directory without replacement to {}: {err}",
            destination.display()
        ))
    })
}

fn rollback_hydrated_vendor(
    vendor_destination: &Path,
    import_error: RunError,
) -> Result<SelfBuildHydrationReport, RunError> {
    assert!(vendor_destination.is_dir());
    assert!(!vendor_destination.as_os_str().is_empty());
    match fs::remove_dir_all(vendor_destination) {
        Ok(()) => Err(import_error),
        Err(rollback_error) => Err(RunError::Internal(format!(
            "{import_error}; hydration rollback failed for {}: {rollback_error}",
            vendor_destination.display()
        ))),
    }
}

/// Read back the published bytes and identity, rather than equating a successful
/// write with a complete source artifact.
fn observed_source_bundle_bytes(path: &Path, expected: &SourceBundleManifest) -> Result<u64, RunError> {
    if !matches!(read_source_bundle(path), Ok(observed) if &observed == expected) {
        return Err(RunError::Internal(format!(
            "source bundle {} did not read back as the manifest that was written",
            path.display()
        )));
    }
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|error| RunError::Internal(format!("reading source bundle {} metadata: {error}", path.display())))
}

/// Confirm every imported record through its own durable read, including the
/// pin when the operation promised one. A report's counts are not this proof.
fn observed_imported_source_state(
    manifest: &SourceBundleManifest,
    state_dir: &Path,
    require_pin: bool,
) -> Result<u32, RunError> {
    for record in &manifest.records {
        let path = source_records_dir(state_dir).join(format!("{}.json", record.content_blake3));
        if !matches!(read_record(&path), Ok(observed) if &observed == record) {
            return Err(RunError::Internal(format!(
                "source bundle import did not read back record {}",
                record.identity
            )));
        }
    }
    if require_pin {
        let path = source_pins_dir(state_dir).join(format!("{}.json", manifest.manifest_blake3));
        if !matches!(read_source_bundle(&path), Ok(observed) if &observed == manifest) {
            return Err(RunError::Internal(format!(
                "source bundle import did not read back pin {}",
                manifest.manifest_blake3
            )));
        }
    }
    checked_u32(manifest.records.len(), "observed source state record count")
}

/// Re-snapshot the vendor payload after publication, independently of the
/// import counts and the staging tree that was renamed into the checkout.
fn observed_hydrated_vendor_bytes(manifest: &SourceBundleManifest, checkout: &Path) -> Result<u64, RunError> {
    if manifest.records.iter().any(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION)
    }) {
        let receipt = lock_vendor_acquisition_record(manifest)?;
        let observed = lock_vendor_tree_receipt(&checkout.join(VENDOR_DEPS_DIR_NAME))?;
        if observed.content_blake3 != receipt.metadata[LOCK_VENDOR_OUTPUT_CONTENT_KEY] {
            return Err(RunError::Internal(
                "hydrated lock-vendor output differs from producer content receipt".to_string(),
            ));
        }
        crate::self_build::require_checked_vendor_inputs(checkout)?;
        return Ok(observed.payload_bytes);
    }
    let plan = plan_self_build_hydration(manifest, &manifest.manifest_blake3)?;
    let expected = &manifest.records[plan.vendor_record_index];
    let observed = materialize_source_record_from_path(expected, &checkout.join(VENDOR_DEPS_DIR_NAME), false)?;
    if &observed != expected {
        return Err(RunError::Internal(format!(
            "self-build hydration vendor payload did not read back as record {}",
            expected.identity
        )));
    }
    crate::self_build::require_checked_vendor_inputs(checkout)?;
    Ok(observed.payload_bytes)
}

pub fn verify_source_bundle_state(
    manifest: &SourceBundleManifest,
    state_dir: &Path,
) -> Result<SourceBundleVerifyReport, RunError> {
    validate_manifest(manifest)?;
    assert!(manifest.records.len() <= MAX_SOURCE_RECORDS);
    assert_eq!(manifest.non_claim, SOURCE_BUNDLE_NON_CLAIM);
    let manifest_entries = manifest.records.len();
    let mut missing_record_ids = Vec::with_capacity(manifest_entries);
    let mut stale_record_ids = Vec::with_capacity(manifest_entries);
    let mut rejected_adapter_ids = Vec::with_capacity(manifest_entries);
    let mut untrusted_record_ids = Vec::with_capacity(manifest_entries);
    for record in &manifest.records {
        classify_adapter_readiness(record, &mut rejected_adapter_ids, &mut untrusted_record_ids);
        let record_path = source_records_dir(state_dir).join(format!("{}.json", record.content_blake3));
        if !record_path.exists() {
            missing_record_ids.push(record.identity.clone());
            continue;
        }
        let stored = read_record(&record_path)?;
        if &stored != record {
            stale_record_ids.push(record.identity.clone());
        }
    }
    let ready_class =
        classify_source_state(&missing_record_ids, &stale_record_ids, &rejected_adapter_ids, &untrusted_record_ids);
    Ok(SourceBundleVerifyReport {
        manifest_blake3: manifest.manifest_blake3.clone(),
        ready_class,
        missing_records: missing_record_ids,
        stale_records: stale_record_ids,
        unsupported_records: rejected_adapter_ids,
        untrusted_records: untrusted_record_ids,
        non_claim: SOURCE_BUNDLE_NON_CLAIM,
    })
}

pub fn list_source_bundle(manifest: &SourceBundleManifest) -> Result<SourceBundlePlanReport, RunError> {
    plan_report(manifest)
}

#[cfg(test)]
pub fn offline_preflight_for_derivations(
    roots: &[(String, crunch_glue::CrunchDerivation)],
    state_dir: &Path,
    store_prefix: &str,
    trust: Option<&SourceStoreTrust<'_>>,
) -> Result<SourceOfflinePreflightReport, RunError> {
    let records = collect_build_source_records(roots, store_prefix)?;
    if records.is_empty() {
        return empty_offline_preflight_report();
    }
    let manifest = assemble_source_bundle(records, store_prefix)?;
    offline_preflight_for_manifest(&manifest, state_dir, trust)
}

pub fn offline_preflight_for_file(
    file: &Path,
    import_paths: &[OsString],
    state_dir: &Path,
    store_prefix: &str,
    trust: Option<&SourceStoreTrust<'_>>,
) -> Result<SourceOfflinePreflightReport, RunError> {
    let records = collect_build_source_records_from_files(&[file.to_path_buf()], import_paths, store_prefix)?;
    offline_preflight_for_records(records, state_dir, store_prefix, trust)
}

pub fn offline_preflight_for_build_roots(
    build_roots: &[PathBuf],
    import_paths: &[PathBuf],
    state_dir: &Path,
    store_prefix: &str,
    trust: Option<&SourceStoreTrust<'_>>,
) -> Result<SourceOfflinePreflightReport, RunError> {
    let evaluation_paths = crate::build_cmd::build_import_paths(import_paths)?;
    let records = collect_build_source_records_from_files(build_roots, &evaluation_paths, store_prefix)?;
    offline_preflight_for_records(records, state_dir, store_prefix, trust)
}

fn offline_preflight_for_records(
    records: Vec<SourceRecord>,
    state_dir: &Path,
    store_prefix: &str,
    trust: Option<&SourceStoreTrust<'_>>,
) -> Result<SourceOfflinePreflightReport, RunError> {
    if records.is_empty() {
        return empty_offline_preflight_report();
    }
    let manifest = assemble_source_bundle(records, store_prefix)?;
    offline_preflight_for_manifest(&manifest, state_dir, trust)
}

pub fn offline_preflight_for_manifest(
    manifest: &SourceBundleManifest,
    state_dir: &Path,
    trust: Option<&SourceStoreTrust<'_>>,
) -> Result<SourceOfflinePreflightReport, RunError> {
    validate_manifest(manifest)?;
    let available_sources = read_imported_source_records(state_dir)?;
    let pinned_sources = read_pinned_source_records(state_dir)?;
    classify_offline_preflight(manifest, &available_sources, &pinned_sources, state_dir, trust)
}

pub fn source_offline_preflight_is_ready(report: &SourceOfflinePreflightReport) -> bool {
    report.ready_class == SourceReadiness::Ready
}

pub fn source_fetch_override_plan_for_file(
    file: &Path,
    import_paths: &[OsString],
    state_dir: &Path,
    store_prefix: &str,
    trust: Option<&SourceStoreTrust<'_>>,
) -> Result<SourceFetchOverridePlan, RunError> {
    let records = collect_build_source_records_from_files(&[file.to_path_buf()], import_paths, store_prefix)?;
    source_fetch_override_plan_for_records(records, state_dir, store_prefix, trust)
}

/// Admit only a complete catalog whose bytes and every referenced artifact
/// have locally trusted PathInfo and independently match the producer's lock
/// decisions. The signing key attests local observation, not upstream origin.
pub fn offline_vendor_cache_overrides(
    catalog_path: &Path,
    expected_blake3: &str,
    state_dir: &Path,
    output_dir: &Path,
    store_prefix: &str,
    backend: crunch_store::StoreBackend,
    trusted_keys: &[nix_compat::narinfo::VerifyingKey],
) -> Result<Vec<crunch_build::FetchSourceOverride>, RunError> {
    validate_blake3_hex(Blake3HexValidation {
        value: expected_blake3,
        label: "offline vendor catalog BLAKE3",
    })?;
    if trusted_keys.is_empty() {
        return Err(RunError::Internal("offline vendor cache requires explicit trusted public keys".to_string()));
    }
    let catalog_name = offline_cache_store_name(catalog_path, output_dir, store_prefix)?;
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| RunError::Internal(format!("offline cache verification runtime: {error}")))?;
    runtime.block_on(async {
        let store = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
            backend,
            state_dir: state_dir.to_path_buf(),
            output_dir: output_dir.to_path_buf(),
            remote_cache_urls: Vec::new(),
            fallback_mode: crunch_store::StoreFallbackMode::Practical,
            store_dir: store_prefix.to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        })
        .await
        .map_err(|error| RunError::Internal(format!("opening offline cache store: {error}")))?;
        let parts = store.into_pipeline_store_parts();
        verified_offline_cache_path(&parts.output_lookup, catalog_path, catalog_name, store_prefix, trusted_keys)
            .await?;
        let metadata = fs::metadata(catalog_path)
            .map_err(|error| RunError::Internal(format!("reading offline catalog: {error}")))?;
        if metadata.len() > MAX_OFFLINE_VENDOR_CACHE_BYTES {
            return Err(RunError::Internal("offline vendor catalog exceeds bounded read size".to_string()));
        }
        let bytes =
            fs::read(catalog_path).map_err(|error| RunError::Internal(format!("reading offline catalog: {error}")))?;
        if blake3::hash(&bytes).to_hex().as_str() != expected_blake3 {
            return Err(RunError::Internal("offline vendor catalog digest differs from declared BLAKE3".to_string()));
        }
        let catalog: OfflineVendorCache = serde_json::from_slice(&bytes)
            .map_err(|error| RunError::Internal(format!("parsing offline vendor catalog: {error}")))?;
        if catalog.format != OFFLINE_VENDOR_CACHE_FORMAT
            || catalog.store_prefix != store_prefix
            || catalog.provenance != OFFLINE_VENDOR_LOCAL_PROVENANCE
        {
            return Err(RunError::Internal(
                "offline vendor catalog format, local-integrity provenance or logical store prefix differs".to_string(),
            ));
        }
        let source = offline_cache_physical_path(&catalog.source_bundle_store_path, output_dir, store_prefix)?;
        let source_name = source
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| RunError::Internal("invalid offline source-bundle store path".to_string()))?;
        verified_offline_cache_path(&parts.output_lookup, &source, source_name, store_prefix, trusted_keys).await?;
        let lock_path = source.join("workspace/Cargo.lock");
        if lock_path.is_symlink() || !lock_path.is_file() {
            return Err(RunError::Internal(
                "signed offline source bundle lacks a regular workspace/Cargo.lock".to_string(),
            ));
        }
        let lock = fs::read(&lock_path)
            .map_err(|error| RunError::Internal(format!("reading signed offline Cargo.lock: {error}")))?;
        if lock.len() > mantle_lock_vendor_core::MAX_LOCK_BYTES as usize {
            return Err(RunError::Internal("signed offline Cargo.lock exceeds producer bound".to_string()));
        }
        let table = mantle_lock_vendor_core::shared_table::SharedHashTable::parse(catalog.reviewed_table.as_bytes())
            .map_err(|error| RunError::Internal(format!("offline reviewed table: {error:?}")))?;
        let planned = mantle_lock_vendor_core::plan_cargo_vendor_with_table(
            &lock,
            mantle_lock_vendor_core::Limits::default(),
            Some(&table),
        )
        .map_err(|error| RunError::Internal(format!("offline locked artifact plan: {error:?}")))?;
        if planned.artifacts.is_empty() {
            return Err(RunError::Internal(
                "offline vendor catalog requires at least one locked external artifact".to_string(),
            ));
        }
        let mut seen_artifacts = BTreeSet::new();
        for artifact in &catalog.artifacts {
            if !seen_artifacts.insert((artifact.name.as_str(), artifact.version.as_str())) {
                return Err(RunError::Internal(format!(
                    "duplicate offline vendor catalog artifact: {}@{}",
                    artifact.name, artifact.version,
                )));
            }
        }
        if planned.artifacts.len() != catalog.artifacts.len() {
            let offending = planned
                .artifacts
                .iter()
                .find(|artifact| !seen_artifacts.contains(&(artifact.name.as_str(), artifact.version.as_str())))
                .map(|artifact| format!("missing {}@{}", artifact.name, artifact.version))
                .or_else(|| {
                    catalog
                        .artifacts
                        .iter()
                        .find(|declared| {
                            !planned
                                .artifacts
                                .iter()
                                .any(|expected| declared.name == expected.name && declared.version == expected.version)
                        })
                        .map(|artifact| format!("unexpected {}@{}", artifact.name, artifact.version))
                })
                .ok_or_else(|| {
                    RunError::Internal("offline vendor catalog artifact cardinality is inconsistent".to_string())
                })?;
            return Err(RunError::Internal(format!(
                "offline vendor catalog {offending}; has {} artifacts but signed Cargo.lock requires {}",
                catalog.artifacts.len(),
                planned.artifacts.len(),
            )));
        }
        let mut cache_paths = BTreeMap::new();
        let mut override_paths = BTreeMap::new();
        let mut overrides = Vec::with_capacity(planned.artifacts.len());
        for (expected, declared) in planned.artifacts.iter().zip(&catalog.artifacts) {
            let identity = format!("{}@{}", expected.name, expected.version);
            let mode = match expected.hash_mode {
                mantle_lock_vendor_core::shared_table::HashMode::FlatSha256 => "flat",
                mantle_lock_vendor_core::shared_table::HashMode::RecursiveSha256 => "recursive",
            };
            if declared.name != expected.name
                || declared.version != expected.version
                || declared.sha256 != expected.sha256
                || declared.hash_mode != mode
                || declared.fetch_url != expected.fetch_url
                || declared.git_rev != expected.git_rev
            {
                return Err(RunError::Internal(format!(
                    "offline vendor catalog identity, hash, mode or transport differs for {identity}"
                )));
            }
            let source_path = offline_cache_physical_path(&declared.store_path, output_dir, store_prefix)?;
            let stored_name = source_path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| RunError::Internal(format!("invalid cache store path for {identity}")))?;
            let stored_nar = if let Some(nar) = cache_paths.get(stored_name) {
                *nar
            } else {
                let (nar, _, _) = verified_offline_cache_path(
                    &parts.output_lookup,
                    &source_path,
                    stored_name,
                    store_prefix,
                    trusted_keys,
                )
                .await?;
                cache_paths.insert(stored_name.to_string(), nar);
                nar
            };
            let kind = if mode == "flat" {
                if !source_path.is_file() || source_path.is_symlink() {
                    return Err(RunError::Internal(format!("offline crate cache is not a regular file: {identity}")));
                }
                use sha2::Digest as _;
                let mut hasher = sha2::Sha256::new();
                let mut input = fs::File::open(&source_path)
                    .map_err(|error| RunError::Internal(format!("opening offline crate {identity}: {error}")))?;
                let mut buffer = [0_u8; 65_536];
                loop {
                    let read = input
                        .read(&mut buffer)
                        .map_err(|error| RunError::Internal(format!("reading offline crate {identity}: {error}")))?;
                    if read == 0 {
                        break;
                    };
                    hasher.update(&buffer[..read]);
                }
                if HEXLOWER.encode(&hasher.finalize()) != expected.sha256 {
                    return Err(RunError::Internal(format!("offline crate archive SHA-256 differs for {identity}")));
                }
                crunch_build::FetchSourceOverrideKind::File
            } else {
                if !source_path.is_dir() || source_path.is_symlink() || HEXLOWER.encode(&stored_nar) != expected.sha256
                {
                    return Err(RunError::Internal(format!("offline reviewed Git NAR SHA-256 differs for {identity}")));
                }
                crunch_build::FetchSourceOverrideKind::Git
            };
            let key = (mode, declared.fetch_url.as_str(), declared.git_rev.as_deref());
            if let Some(prior) = override_paths.insert(key, declared.store_path.as_str()) {
                if prior != declared.store_path {
                    return Err(RunError::Internal(format!("contradictory offline Git source paths for {identity}")));
                }
                continue;
            }
            overrides.push(crunch_build::FetchSourceOverride {
                url: declared.fetch_url.clone(),
                kind,
                rev: declared.git_rev.clone(),
                payload_path: source_path,
                source_state_blake3: expected_blake3.to_string(),
            });
        }
        Ok(overrides)
    })
}

fn offline_cache_store_name<'a>(path: &'a Path, output_dir: &Path, store_prefix: &str) -> Result<&'a str, RunError> {
    if path.is_symlink() || !path.exists() || path.parent() != Some(output_dir) {
        return Err(RunError::Internal(format!(
            "offline artifact must be directly exported from the declared store: {}",
            path.display()
        )));
    }
    let name = path
        .file_name()
        .and_then(|entry| entry.to_str())
        .ok_or_else(|| RunError::Internal("offline store artifact name is not UTF-8".to_string()))?;
    let logical = format!("{store_prefix}/{name}");
    nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(logical.as_bytes(), store_prefix)
        .map_err(|error| RunError::Internal(format!("invalid offline store identity {name}: {error}")))?;
    Ok(name)
}

fn offline_cache_physical_path(logical: &str, output_dir: &Path, store_prefix: &str) -> Result<PathBuf, RunError> {
    let path =
        nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(logical.as_bytes(), store_prefix)
            .map_err(|error| RunError::Internal(format!("invalid declared offline store path {logical}: {error}")))?;
    let physical = output_dir.join(path.to_string());
    offline_cache_store_name(&physical, output_dir, store_prefix)?;
    Ok(physical)
}

async fn verified_offline_cache_path(
    lookup: &crunch_store::OutputLookup,
    physical: &Path,
    name: &str,
    store_prefix: &str,
    trusted_keys: &[nix_compat::narinfo::VerifyingKey],
) -> Result<([u8; 32], u64, String), RunError> {
    let logical = format!("{store_prefix}/{name}");
    let path =
        nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(logical.as_bytes(), store_prefix)
            .map_err(|error| RunError::Internal(format!("invalid offline store identity {name}: {error}")))?;
    let info = lookup
        .find(&path)
        .await
        .map_err(|error| RunError::Internal(format!("reading offline PathInfo {name}: {error}")))?
        .ok_or_else(|| RunError::Internal(format!("missing signed offline PathInfo: {name}")))?;
    if info.store_path != path {
        return Err(RunError::Internal(format!("offline PathInfo identity differs for {name}")));
    }
    let references: Vec<_> = info.references.iter().map(|reference| reference.as_ref()).collect();
    let fingerprint = nix_compat::narinfo::fingerprint_with_store_dir(
        &info.store_path.as_ref(),
        &info.nar_sha256,
        info.nar_size,
        references.iter(),
        store_prefix,
    );
    if !info
        .signatures
        .iter()
        .any(|signature| trusted_keys.iter().any(|key| key.verify(&fingerprint, &signature.as_ref())))
    {
        return Err(RunError::Internal(format!("untrusted or unsigned offline PathInfo: {name}")));
    }
    let observation = crunch_nar::observe_path_blocking(
        physical.to_path_buf(),
        crunch_nar::FilesystemNarRequest::new(
            HashAlgo::Sha256,
            crunch_nar::CaseHackPolicy::native(),
            MAX_SOURCE_TOTAL_BYTES,
        ),
    )
    .await
    .map_err(|error| RunError::Internal(format!("observing offline NAR {name}: {error}")))?;
    if observation.digest.digest_as_bytes() != info.nar_sha256 || observation.nar_size != info.nar_size {
        return Err(RunError::Internal(format!("signed offline NAR differs from physical bytes: {name}")));
    }
    Ok((info.nar_sha256, info.nar_size, blake3::hash(fingerprint.as_bytes()).to_hex().to_string()))
}

pub(crate) fn verify_signed_store_root(
    logical: &str,
    state_dir: &Path,
    store_prefix: &str,
    trust: &SourceStoreTrust<'_>,
) -> Result<StorePathAttestation, RunError> {
    if trust.trusted_keys.is_empty() || !trust.output_dir.is_absolute() {
        return Err(RunError::Internal(
            "store-path attestation requires explicit trusted keys and absolute output store".to_string(),
        ));
    }
    let store_metadata = fs::symlink_metadata(trust.output_dir).map_err(|error| {
        RunError::Internal(format!("reading attested output store {}: {error}", trust.output_dir.display()))
    })?;
    if !store_metadata.is_dir() || store_metadata.file_type().is_symlink() {
        return Err(RunError::Internal("attested output store must be a direct directory".to_string()));
    }
    let physical = offline_cache_physical_path(logical, trust.output_dir, store_prefix)?;
    let metadata = fs::symlink_metadata(&physical)
        .map_err(|error| RunError::Internal(format!("reading attested store root {}: {error}", physical.display())))?;
    if metadata.file_type().is_symlink() || !(metadata.is_dir() || metadata.is_file()) {
        return Err(RunError::Internal(format!(
            "attested store root is not a direct physical store output: {}",
            physical.display()
        )));
    }
    let name = physical
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| RunError::Internal("attested store path has no UTF-8 basename".to_string()))?;
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| RunError::Internal(format!("store-root verification runtime: {error}")))?;
    let (nar_sha256, nar_size, signed_fingerprint_blake3) = runtime.block_on(async {
        let store = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
            backend: trust.backend,
            state_dir: state_dir.to_path_buf(),
            output_dir: trust.output_dir.to_path_buf(),
            remote_cache_urls: Vec::new(),
            fallback_mode: crunch_store::StoreFallbackMode::Practical,
            store_dir: store_prefix.to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        })
        .await
        .map_err(|error| RunError::Internal(format!("opening attested store: {error}")))?;
        let parts = store.into_pipeline_store_parts();
        verified_offline_cache_path(&parts.output_lookup, &physical, name, store_prefix, trust.trusted_keys).await
    })?;
    Ok(StorePathAttestation {
        logical_store_path: logical.to_string(),
        nar_sha256: HEXLOWER.encode(&nar_sha256),
        nar_size,
        signed_fingerprint_blake3,
    })
}

// r[impl source_transports.source_bundle_realizes_fetcher_inputs]
pub fn full_proof_source_fetch_override_plan(
    state_dir: &Path,
    manifest_blake3: &str,
) -> Result<SourceFetchOverridePlan, RunError> {
    validate_blake3_hex(Blake3HexValidation {
        value: manifest_blake3,
        label: "full-proof source manifest BLAKE3",
    })?;
    let pin_path = source_pins_dir(state_dir).join(format!("{manifest_blake3}.json"));
    let manifest = read_source_bundle(&pin_path).map_err(|error| {
        RunError::Internal(format!("reading pinned full-proof source manifest {}: {error}", pin_path.display()))
    })?;
    let mode = if manifest.records.iter().any(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION)
    }) {
        let receipt = lock_vendor_acquisition_record(&manifest)?;
        BootstrapSourceBundleMode::parse(&receipt.metadata[RECORD_METADATA_PROFILE_MODE_KEY])?
    } else {
        let hydration_plan = plan_self_build_hydration(&manifest, manifest_blake3)?;
        hydration_profile_mode(&manifest, &hydration_plan)?
    };
    if !matches!(
        mode,
        BootstrapSourceBundleMode::FreshCloneFixedPoint | BootstrapSourceBundleMode::FreshCloneLockVendorFixedPoint
    ) {
        return Err(RunError::Internal(format!(
            "self-build offline source policy requires fresh-clone-fixed-point or fresh-clone-lock-vendor-fixed-point profile, got {}",
            mode.as_str()
        )));
    }
    let available_sources = read_imported_source_records(state_dir)?;
    let pinned_sources = read_pinned_source_records(state_dir)?;
    let report = classify_offline_preflight(&manifest, &available_sources, &pinned_sources, state_dir, None)?;
    if !source_offline_preflight_is_ready(&report) {
        return Err(RunError::Internal(format!("full-proof source preflight is not ready: {:?}", report.ready_class)));
    }
    let (overrides, scratch_dirs) = source_fetch_overrides_for_manifest(
        &manifest,
        &available_sources,
        &pinned_sources,
        &report.source_state_blake3,
    )?;
    if overrides.is_empty() {
        return Err(RunError::Internal("full-proof source manifest has no fixed fetcher records".to_string()));
    }
    assert!(!overrides.is_empty());
    assert_eq!(report.manifest_blake3.as_deref(), Some(manifest_blake3));
    Ok(SourceFetchOverridePlan {
        report,
        overrides,
        _scratch_dirs: scratch_dirs,
    })
}

fn hydration_profile_mode(
    manifest: &SourceBundleManifest,
    plan: &SelfBuildHydrationPlan,
) -> Result<BootstrapSourceBundleMode, RunError> {
    let mode = manifest.records[plan.vendor_record_index]
        .metadata
        .get(RECORD_METADATA_PROFILE_MODE_KEY)
        .ok_or_else(|| RunError::Internal("self-build hydration vendor record is missing profile mode".to_string()))?;
    BootstrapSourceBundleMode::parse(mode)
}

pub fn bootstrap_legacy_seed_fetch_override_plan(
    state_dir: &Path,
    provider_raw_url: &str,
) -> Result<SourceFetchOverridePlan, RunError> {
    if provider_raw_url.is_empty() {
        return Err(RunError::Internal("bootstrap provider raw URL must not be empty".to_string()));
    }
    assert!(!provider_raw_url.is_empty());
    let available_sources = read_imported_source_records(state_dir)?;
    let pinned_sources = read_pinned_source_records(state_dir)?;
    let record = available_sources
        .iter()
        .find(|record| bootstrap_provider_archive_record_matches(record, BootstrapSourceBundleMode::LegacySeed))
        .ok_or_else(|| RunError::Internal("missing bootstrap provider archive source state".to_string()))?;
    if !source_record_is_pinned(record, record, &pinned_sources) {
        return Err(RunError::Internal("unpinned bootstrap provider archive source state".to_string()));
    }
    if record.files.is_empty() {
        return Err(RunError::Internal(
            "bootstrap provider archive source state has no materialized payload".to_string(),
        ));
    }
    assert!(source_record_is_pinned(record, record, &pinned_sources));
    assert!(!record.files.is_empty());
    let source_state_blake3 = digest_offline_preflight_state(None, std::slice::from_ref(record))?;
    let scratch_dir = tempfile::Builder::new()
        .prefix("mantle-bootstrap-source-fetch-")
        .tempdir()
        .map_err(|err| RunError::Internal(format!("creating bootstrap source fetch scratch dir: {err}")))?;
    let payload_path = scratch_dir.path().join("payload");
    materialize_source_record_payload(record, &payload_path)?;
    let preflight_receipt = SourceOfflinePreflightReport {
        format: SOURCE_OFFLINE_PREFLIGHT_FORMAT,
        manifest_blake3: None,
        source_state_blake3: source_state_blake3.clone(),
        ready_class: SourceReadiness::Ready,
        record_count: 1,
        missing_records: Vec::new(),
        stale_records: Vec::new(),
        unsupported_records: Vec::new(),
        untrusted_records: Vec::new(),
        network_required_records: Vec::new(),
        unpinned_records: Vec::new(),
        next_actions: Vec::new(),
        records: vec![summary_for_record(record)?],
        non_claim: SOURCE_BUNDLE_NON_CLAIM,
    };
    Ok(SourceFetchOverridePlan {
        report: preflight_receipt,
        overrides: vec![crunch_build::FetchSourceOverride {
            url: provider_raw_url.to_string(),
            kind: crunch_build::FetchSourceOverrideKind::Tarball,
            rev: None,
            payload_path,
            source_state_blake3,
        }],
        _scratch_dirs: vec![scratch_dir],
    })
}

#[cfg(test)]
pub fn source_fetch_override_plan_for_derivations(
    roots: &[(String, crunch_glue::CrunchDerivation)],
    state_dir: &Path,
    store_prefix: &str,
    trust: Option<&SourceStoreTrust<'_>>,
) -> Result<SourceFetchOverridePlan, RunError> {
    let records = collect_build_source_records(roots, store_prefix)?;
    source_fetch_override_plan_for_records(records, state_dir, store_prefix, trust)
}

fn source_fetch_override_plan_for_records(
    records: Vec<SourceRecord>,
    state_dir: &Path,
    store_prefix: &str,
    trust: Option<&SourceStoreTrust<'_>>,
) -> Result<SourceFetchOverridePlan, RunError> {
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    assert!(store_prefix.starts_with('/'));
    if records.is_empty() {
        return Ok(SourceFetchOverridePlan {
            report: empty_offline_preflight_report()?,
            overrides: Vec::new(),
            _scratch_dirs: Vec::new(),
        });
    }
    let manifest = assemble_source_bundle(records, store_prefix)?;
    let available_sources = read_imported_source_records(state_dir)?;
    let pinned_sources = read_pinned_source_records(state_dir)?;
    let preflight_receipt =
        classify_offline_preflight(&manifest, &available_sources, &pinned_sources, state_dir, trust)?;
    if !source_offline_preflight_is_ready(&preflight_receipt) {
        return Err(RunError::Internal(format!(
            "offline source preflight is not ready: {:?}",
            preflight_receipt.ready_class
        )));
    }
    let (overrides, scratch_dirs) = source_fetch_overrides_for_manifest(
        &manifest,
        &available_sources,
        &pinned_sources,
        &preflight_receipt.source_state_blake3,
    )?;
    Ok(SourceFetchOverridePlan {
        report: preflight_receipt,
        overrides,
        _scratch_dirs: scratch_dirs,
    })
}

fn canonicalize_source_spec(spec: &SourceSpec, store_prefix: &str) -> Result<SourceRecord, RunError> {
    source_record_from_path(SourceRecordPathRequest {
        kind: spec.kind.clone(),
        identity: spec.identity.clone(),
        path: &spec.path,
        store_prefix,
        metadata: BTreeMap::new(),
        adapter: spec.adapter.clone(),
        is_skipping_git_dir: false,
        allow_large_file_chunks: false,
        root_entry_allowlist: None,
        skip_lock_vendor_table: false,
    })
}

fn source_record_from_path(request: SourceRecordPathRequest<'_>) -> Result<SourceRecord, RunError> {
    validate_identity(&request.identity)?;
    validate_adapter_metadata(request.adapter.as_ref())?;
    let (files, payload_bytes) = canonicalize_payload_entries_with_policy(
        request.path,
        request.is_skipping_git_dir,
        request.allow_large_file_chunks,
        request.root_entry_allowlist,
        request.skip_lock_vendor_table,
    )?;
    let content_blake3 = digest_source_record_content(&request.kind, &request.metadata, &files)?;
    Ok(SourceRecord {
        store_prefix: record_store_prefix(&request.kind, request.store_prefix),
        kind: request.kind,
        identity: request.identity,
        adapter: request.adapter,
        metadata: request.metadata,
        payload_bytes,
        content_blake3,
        files,
        store_path_attestation: None,
    })
}

/// Recapture source bytes without changing the admitted record's authority metadata.
pub(crate) fn recapture_source_record_payload(record: &mut SourceRecord, path: &Path) -> Result<(), RunError> {
    if record.store_path_attestation.is_some() {
        return Err(RunError::Internal("cannot recapture an attested store-path record".into()));
    }
    let is_mantle_source = record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
        == Some(BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE);
    let mantle_entries = is_mantle_source.then(|| {
        crate::self_build::STAGED_SOURCE_TOP_LEVEL_ENTRIES
            .iter()
            .copied()
            .filter(|entry| *entry != VENDOR_DEPS_DIR_NAME)
            .collect::<Vec<_>>()
    });
    let (files, payload_bytes) =
        canonicalize_payload_entries_with_policy(path, is_mantle_source, true, mantle_entries.as_deref(), false)?;
    let content_blake3 = digest_source_record_content(&record.kind, &record.metadata, &files)?;
    record.files = files;
    record.payload_bytes = payload_bytes;
    record.content_blake3 = content_blake3;
    assert!(record.store_path_attestation.is_none());
    assert!(!record.content_blake3.is_empty());
    Ok(())
}

fn validate_bootstrap_profile_input(
    input: &BootstrapSourceBundleProfileInput,
    store_prefix: &str,
) -> Result<(), RunError> {
    if !store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!("store prefix must be absolute: {store_prefix}")));
    }
    if input.mode.requires_bootstrap_sources() && input.bootstrap_sources.is_empty() {
        return Err(RunError::Internal("bootstrap profile requires at least one bootstrap source archive".to_string()));
    }
    if input.mode == BootstrapSourceBundleMode::SourceBuiltFixedPoint {
        if input.bootstrap_sources.len() != 1 {
            return Err(RunError::Internal(
                "source-built-fixed-point profile requires exactly one original native --bootstrap-source manifest"
                    .to_string(),
            ));
        }
        if input.stagex_source_bundle.is_none() {
            return Err(RunError::Internal(
                "source-built-fixed-point profile requires --stagex-source-bundle".to_string(),
            ));
        }
        if input.proof_inputs.len() != 1 {
            return Err(RunError::Internal(
                "source-built-fixed-point profile requires exactly one Rust archive-set --proof-input".to_string(),
            ));
        }
    }
    if input.mode.requires_full_self_build_inputs() {
        if input.mantle_source.is_none() {
            return Err(RunError::Internal("self-build bootstrap profile requires --mantle-source".to_string()));
        }
        if input.proof_inputs.is_empty() {
            return Err(RunError::Internal(
                "self-build bootstrap profile requires at least one --proof-input".to_string(),
            ));
        }
    }
    if input.mode.requires_vendor_inputs() && input.vendor_deps.is_none() {
        return Err(RunError::Internal(format!("{} bootstrap profile requires --vendor-deps", input.mode.as_str())));
    }
    if input.mode.is_lock_vendor() {
        if input.vendor_deps.is_some() {
            return Err(RunError::Internal("lock-vendor profile excludes --vendor-deps payload; use --excluded-vendor-deps only for parity measurement".to_string()));
        }
        if input.mantle_source.is_none() {
            return Err(RunError::Internal(
                "lock-vendor profile requires --mantle-source containing Cargo.lock".to_string(),
            ));
        }
        if input.lock_vendor.is_none() {
            return Err(RunError::Internal(
                "lock-vendor profile requires producer, selected table, output and excluded vendor inputs".to_string(),
            ));
        }
    } else if input.lock_vendor.is_some() {
        return Err(RunError::Internal(
            "lock-vendor inputs require a fresh-clone-lock-vendor profile mode".to_string(),
        ));
    }
    if input.bootstrap_sources.len() > MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("bootstrap profile source count exceeds {MAX_SOURCE_RECORDS}")));
    }
    if input.proof_inputs.len() > MAX_SOURCE_RECORDS || input.supplemental_records.len() > MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("bootstrap profile source count exceeds {MAX_SOURCE_RECORDS}")));
    }
    validate_supplemental_profile_records(input)?;
    assert!(store_prefix.starts_with('/'));
    assert!(!input.mode.requires_bootstrap_sources() || !input.bootstrap_sources.is_empty());
    assert!(input.mode != BootstrapSourceBundleMode::SourceBuiltFixedPoint || input.stagex_source_bundle.is_some());
    assert!(!input.mode.requires_vendor_inputs() || input.vendor_deps.is_some());
    assert!(!input.mode.requires_supplemental_fetch_closure() || !input.supplemental_records.is_empty());
    Ok(())
}

fn validate_supplemental_profile_records(input: &BootstrapSourceBundleProfileInput) -> Result<(), RunError> {
    if input.mode.requires_supplemental_fetch_closure() && input.supplemental_records.is_empty() {
        return Err(RunError::Internal(format!(
            "{} profile requires materialized --include-bundle fetch records",
            input.mode.as_str()
        )));
    }
    if !input.mode.requires_supplemental_fetch_closure() && !input.supplemental_records.is_empty() {
        return Err(RunError::Internal(format!(
            "{} profile does not accept supplemental source bundles",
            input.mode.as_str()
        )));
    }
    for record in &input.supplemental_records {
        if !source_record_is_fetcher_input(record) || record.files.is_empty() {
            return Err(RunError::Internal(format!(
                "supplemental full-proof record {} must be a materialized fixed fetcher input",
                record.identity
            )));
        }
        validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    }
    Ok(())
}

fn bootstrap_profile_record(request: BootstrapProfileRecordRequest<'_>) -> Result<SourceRecord, RunError> {
    let mut metadata = BTreeMap::new();
    metadata.insert(RECORD_METADATA_PROFILE_MODE_KEY.to_string(), request.mode.as_str().to_string());
    metadata.insert(RECORD_METADATA_PROFILE_CLASS_KEY.to_string(), request.class.to_string());
    if let Some(provider_metadata) = request.provider_metadata {
        metadata.insert(RECORD_METADATA_PROVIDER_KIND_KEY.to_string(), provider_metadata.provider_kind.clone());
        metadata.insert(RECORD_METADATA_PROVIDER_SCHEMA_KEY.to_string(), provider_metadata.schema_version.clone());
    }
    let is_mantle_source = request.class == BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE;
    let mantle_source_entries = crate::self_build::STAGED_SOURCE_TOP_LEVEL_ENTRIES
        .iter()
        .copied()
        .filter(|entry| *entry != VENDOR_DEPS_DIR_NAME)
        .collect::<Vec<_>>();
    let root_entry_allowlist = is_mantle_source.then_some(mantle_source_entries.as_slice());
    source_record_from_path(SourceRecordPathRequest {
        kind: request.kind,
        identity: request.identity,
        path: request.path,
        store_prefix: request.store_prefix,
        metadata,
        adapter: None,
        is_skipping_git_dir: is_mantle_source,
        allow_large_file_chunks: request.mode == BootstrapSourceBundleMode::SourceBuiltFixedPoint,
        root_entry_allowlist,
        skip_lock_vendor_table: is_mantle_source && request.mode.is_lock_vendor(),
    })
}

fn bootstrap_indexed_identity(class: &str, index: usize) -> Result<String, RunError> {
    let display_index = index
        .checked_add(1)
        .ok_or_else(|| RunError::Internal("bootstrap profile index overflow".to_string()))?;
    let identity = format!("{class}-{display_index:0width$}", width = BOOTSTRAP_PROFILE_INDEX_WIDTH);
    validate_identity(&identity)?;
    Ok(identity)
}

fn read_bootstrap_provider_profile_metadata(
    mode: BootstrapSourceBundleMode,
    path: &Path,
) -> Result<BootstrapProviderProfileMetadata, RunError> {
    let bytes = fs::read(path)
        .map_err(|err| RunError::Internal(format!("reading bootstrap provider manifest {}: {err}", path.display())))?;
    if mode == BootstrapSourceBundleMode::SourceBuiltFixedPoint {
        return read_stagex_lineage_profile_metadata(path, &bytes);
    }
    let value = serde_json::from_slice::<serde_json::Value>(&bytes)
        .map_err(|err| RunError::Internal(format!("parsing bootstrap provider manifest {}: {err}", path.display())))?;
    let provider_kind = provider_kind_from_json(&value).ok_or_else(|| {
        RunError::Internal("bootstrap provider manifest missing provider_kind or provider.id".to_string())
    })?;
    let schema_version = provider_schema_from_json(&value);
    validate_provider_manifest_has_boundary_metadata(&value)?;
    Ok(BootstrapProviderProfileMetadata {
        provider_kind,
        schema_version,
    })
}

fn read_stagex_lineage_profile_metadata(
    path: &Path,
    bytes: &[u8],
) -> Result<BootstrapProviderProfileMetadata, RunError> {
    let lineage = serde_json::from_slice::<crunch_bootstrap_core::LineageManifest>(bytes)
        .map_err(|err| RunError::Internal(format!("parsing StageX lineage manifest {}: {err}", path.display())))?;
    crunch_bootstrap_core::admit_lineage_manifest(&lineage).map_err(|error| {
        RunError::Internal(format!("StageX lineage manifest {} is invalid: {error}", path.display()))
    })?;
    let metadata = BootstrapProviderProfileMetadata {
        provider_kind: BOOTSTRAP_PROVIDER_KIND_STAGEX_LINEAGE.to_string(),
        schema_version: "1".to_string(),
    };
    assert!(!lineage.stage_graph.is_empty());
    assert_eq!(metadata.provider_kind, BOOTSTRAP_PROVIDER_KIND_STAGEX_LINEAGE);
    Ok(metadata)
}

fn provider_kind_from_json(value: &serde_json::Value) -> Option<String> {
    value
        .get("provider_kind")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("provider_id").and_then(serde_json::Value::as_str))
        .or_else(|| value.get("provider").and_then(|provider| provider.get("id")).and_then(serde_json::Value::as_str))
        .map(str::to_string)
}

fn provider_schema_from_json(value: &serde_json::Value) -> String {
    value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .map(|version| version.to_string())
        .unwrap_or_else(|| "1".to_string())
}

fn validate_provider_manifest_has_boundary_metadata(value: &serde_json::Value) -> Result<(), RunError> {
    if value.get("reduction").is_none() {
        return Err(RunError::Internal("bootstrap provider manifest missing reduced-provider provenance".to_string()));
    }
    if value.get("normalized_seed_contract").is_none() && value.get("target").is_none() {
        return Err(RunError::Internal(
            "bootstrap provider manifest missing normalized seed contract facts".to_string(),
        ));
    }
    Ok(())
}

fn validate_bootstrap_provider_kind(mode: BootstrapSourceBundleMode, provider_kind: &str) -> Result<(), RunError> {
    let expected = mode.expected_provider_kind();
    if provider_kind == expected {
        return Ok(());
    }
    Err(RunError::Internal(format!(
        "bootstrap provider kind mismatch for {}: expected {expected}, got {provider_kind}",
        mode.as_str()
    )))
}

fn canonicalize_fetch_payload_entries(
    path: &Path,
    is_skipping_git_dir: bool,
) -> Result<(Vec<SourceFileEntry>, u64), RunError> {
    canonicalize_payload_entries_with_policy(path, is_skipping_git_dir, true, None, false)
}

fn canonicalize_payload_entries_with_policy(
    path: &Path,
    is_skipping_git_dir: bool,
    allow_large_file_chunks: bool,
    root_entry_allowlist: Option<&[&str]>,
    skip_lock_vendor_table: bool,
) -> Result<(Vec<SourceFileEntry>, u64), RunError> {
    let root = fs::canonicalize(path)
        .map_err(|err| RunError::Internal(format!("canonicalizing source path {}: {err}", path.display())))?;
    let metadata = fs::symlink_metadata(&root)
        .map_err(|err| RunError::Internal(format!("reading source metadata {}: {err}", root.display())))?;
    let relative_root = if metadata.is_file() || metadata.file_type().is_symlink() {
        root.parent()
            .ok_or_else(|| RunError::Internal(format!("source path {} has no parent", root.display())))?
            .to_path_buf()
    } else {
        root.clone()
    };
    assert!(root.is_absolute());
    assert!(relative_root.is_absolute());
    let mut collection = SourceEntryCollection {
        files: Vec::new(),
        payload_bytes: 0,
        visited_nodes_len: 0,
    };
    collect_source_entries(
        &relative_root,
        &root,
        is_skipping_git_dir,
        allow_large_file_chunks,
        root_entry_allowlist,
        skip_lock_vendor_table,
        &mut collection,
    )?;
    collection
        .files
        .sort_by(|left, right| left.path.cmp(&right.path).then(left.chunk_index.cmp(&right.chunk_index)));
    assert!(collection.files.len() <= MAX_SOURCE_FILES_PER_RECORD);
    assert!(collection.payload_bytes <= MAX_SOURCE_TOTAL_BYTES);
    Ok((collection.files, collection.payload_bytes))
}

fn collect_source_entries(
    root: &Path,
    current: &Path,
    is_skipping_git_dir: bool,
    allow_large_file_chunks: bool,
    root_entry_allowlist: Option<&[&str]>,
    skip_lock_vendor_table: bool,
    collection: &mut SourceEntryCollection,
) -> Result<(), RunError> {
    assert!(current.starts_with(root));
    assert!(collection.files.len() <= MAX_SOURCE_FILES_PER_RECORD);
    let mut pending_paths = Vec::with_capacity(1);
    pending_paths.push(current.to_path_buf());
    for _ in 0..MAX_SOURCE_FILES_PER_RECORD {
        let Some(next_path) = pending_paths.pop() else {
            assert!(pending_paths.is_empty());
            assert!(collection.visited_nodes_len <= MAX_SOURCE_FILES_PER_RECORD);
            return Ok(());
        };
        collection.visited_nodes_len = collection
            .visited_nodes_len
            .checked_add(1)
            .ok_or_else(|| RunError::Internal("source entry walk count overflow".to_string()))?;
        let metadata = fs::symlink_metadata(&next_path)
            .map_err(|err| RunError::Internal(format!("reading source metadata {}: {err}", next_path.display())))?;
        if metadata.is_dir() {
            let allowlist = (next_path == root).then_some(root_entry_allowlist).flatten();
            let mut children = read_sorted_source_children(&next_path, is_skipping_git_dir, allowlist)?;
            if skip_lock_vendor_table && next_path.strip_prefix(root).ok() == Some(Path::new("bootstrap/pins")) {
                children.retain(|path| path.file_name().is_none_or(|name| name != "cargo-shared-lock-hashes-v1"));
            }
            reserve_pending_source_paths(&mut pending_paths, children.len())?;
            pending_paths.extend(children.into_iter().rev());
            continue;
        }
        let files = source_file_entries(root, &next_path, &metadata, allow_large_file_chunks)?;
        for file in files {
            append_source_file_entry(collection, file)?;
        }
    }
    Err(RunError::Internal(format!("source entry walk exceeds {MAX_SOURCE_FILES_PER_RECORD} nodes")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LockVendorTreeReceipt {
    content_blake3: String,
    payload_bytes: u64,
}

/// Observe content, modes and empty directories without retaining vendor
/// bytes in the source manifest. Both the old tree and producer output use
/// the same bounded walk; hydration repeats it before and after publication.
fn lock_vendor_tree_receipt(path: &Path) -> Result<LockVendorTreeReceipt, RunError> {
    let root_meta = fs::symlink_metadata(path)
        .map_err(|error| RunError::Internal(format!("reading lock-vendor tree {}: {error}", path.display())))?;
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Err(RunError::Internal(format!("lock-vendor tree is not an ordinary directory: {}", path.display())));
    }
    let root = fs::canonicalize(path)
        .map_err(|error| RunError::Internal(format!("canonicalizing lock-vendor tree {}: {error}", path.display())))?;
    let mut pending = vec![root.clone()];
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle-lock-vendor-tree-v1\0");
    let mut payload_bytes = 0u64;
    for _ in 0..MAX_SOURCE_FILES_PER_RECORD {
        let Some(current) = pending.pop() else {
            return Ok(LockVendorTreeReceipt {
                content_blake3: hasher.finalize().to_hex().to_string(),
                payload_bytes,
            });
        };
        let metadata = fs::symlink_metadata(&current)
            .map_err(|error| RunError::Internal(format!("reading lock-vendor entry {}: {error}", current.display())))?;
        let relative = current
            .strip_prefix(&root)
            .map_err(|error| RunError::Internal(format!("lock-vendor path escaped root: {error}")))?;
        let name = relative
            .to_str()
            .ok_or_else(|| RunError::Internal(format!("lock-vendor path is not UTF-8: {}", relative.display())))?;
        let name_length = u64::try_from(name.len())
            .map_err(|_| RunError::Internal("lock-vendor path length exceeds u64".to_string()))?;
        hasher.update(&name_length.to_le_bytes());
        hasher.update(name.as_bytes());
        if metadata.file_type().is_symlink() {
            return Err(RunError::Internal(format!("lock-vendor tree contains a symlink: {}", current.display())));
        }
        if metadata.is_dir() {
            hasher.update(b"d");
            let children = read_sorted_source_children(&current, false, None)?;
            reserve_pending_source_paths(&mut pending, children.len())?;
            pending.extend(children.into_iter().rev());
        } else if metadata.is_file() {
            hasher.update(b"f");
            hasher.update(&[u8::from(is_executable(&metadata))]);
            hasher.update(&metadata.len().to_le_bytes());
            payload_bytes = payload_bytes
                .checked_add(metadata.len())
                .ok_or_else(|| RunError::Internal("lock-vendor payload byte count overflow".to_string()))?;
            if payload_bytes > MAX_SOURCE_TOTAL_BYTES {
                return Err(RunError::Internal(format!("lock-vendor payload exceeds {MAX_SOURCE_TOTAL_BYTES} bytes")));
            }
            let mut file = fs::File::open(&current).map_err(|error| {
                RunError::Internal(format!("opening lock-vendor file {}: {error}", current.display()))
            })?;
            let mut buffer = [0u8; 64 * 1024];
            let mut observed = 0u64;
            loop {
                let bytes = file.read(&mut buffer).map_err(|error| {
                    RunError::Internal(format!("reading lock-vendor file {}: {error}", current.display()))
                })?;
                if bytes == 0 {
                    break;
                }
                observed = observed
                    .checked_add(bytes as u64)
                    .ok_or_else(|| RunError::Internal("lock-vendor file size overflow".to_string()))?;
                if observed > metadata.len() {
                    return Err(RunError::Internal(format!(
                        "lock-vendor file grew during observation: {}",
                        current.display()
                    )));
                }
                hasher.update(&buffer[..bytes]);
            }
            if observed != metadata.len() {
                return Err(RunError::Internal(format!(
                    "lock-vendor file changed during observation: {}",
                    current.display()
                )));
            }
        } else {
            return Err(RunError::Internal(format!("lock-vendor tree contains a special file: {}", current.display())));
        }
    }
    Err(RunError::Internal(format!("lock-vendor tree exceeds {MAX_SOURCE_FILES_PER_RECORD} entries")))
}

fn copy_lock_vendor_tree(source: &Path, destination: &Path) -> Result<(), RunError> {
    let root_metadata = fs::symlink_metadata(source)
        .map_err(|error| RunError::Internal(format!("reading producer vendor output {}: {error}", source.display())))?;
    if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() || destination.exists() {
        return Err(RunError::Internal(
            "producer vendor output must be an ordinary directory and hydration staging must be absent".to_string(),
        ));
    }
    let root = fs::canonicalize(source)
        .map_err(|error| RunError::Internal(format!("canonicalizing producer vendor output: {error}")))?;
    let mut pending = vec![root.clone()];
    for _ in 0..MAX_SOURCE_FILES_PER_RECORD {
        let Some(current) = pending.pop() else { return Ok(()) };
        let metadata = fs::symlink_metadata(&current).map_err(|error| {
            RunError::Internal(format!("reading producer vendor entry {}: {error}", current.display()))
        })?;
        if metadata.file_type().is_symlink() {
            return Err(RunError::Internal(format!(
                "producer vendor output contains a symlink: {}",
                current.display()
            )));
        }
        let relative = current
            .strip_prefix(&root)
            .map_err(|error| RunError::Internal(format!("producer vendor entry escaped root: {error}")))?;
        let target = destination.join(relative);
        if metadata.is_dir() {
            fs::create_dir(&target).map_err(|error| {
                RunError::Internal(format!("creating hydrated vendor directory {}: {error}", target.display()))
            })?;
            let children = read_sorted_source_children(&current, false, None)?;
            reserve_pending_source_paths(&mut pending, children.len())?;
            pending.extend(children.into_iter().rev());
        } else if metadata.is_file() {
            fs::copy(&current, &target).map_err(|error| {
                RunError::Internal(format!("copying verified vendor file {}: {error}", current.display()))
            })?;
            fs::set_permissions(&target, metadata.permissions()).map_err(|error| {
                RunError::Internal(format!("preserving vendor file mode {}: {error}", target.display()))
            })?;
        } else {
            return Err(RunError::Internal(format!(
                "producer vendor output contains a special file: {}",
                current.display()
            )));
        }
    }
    Err(RunError::Internal(format!("producer vendor output exceeds {MAX_SOURCE_FILES_PER_RECORD} entries")))
}

fn read_sorted_source_children(
    current: &Path,
    is_skipping_git_dir: bool,
    entry_allowlist: Option<&[&str]>,
) -> Result<Vec<PathBuf>, RunError> {
    assert!(current.is_absolute());
    let entries = fs::read_dir(current)
        .map_err(|err| RunError::Internal(format!("reading source dir {}: {err}", current.display())))?;
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|err| RunError::Internal(format!("reading source dir entry {}: {err}", current.display())))?;
        let entry_name = entry.file_name();
        if is_skipping_git_dir && entry_name.to_str() == Some(DOT_GIT_DIR_NAME) {
            continue;
        }
        if let Some(allowlist) = entry_allowlist {
            let is_allowed = entry_name.to_str().is_some_and(|name| allowlist.contains(&name));
            if !is_allowed {
                continue;
            }
        }
        if children.len() >= MAX_SOURCE_FILES_PER_RECORD {
            return Err(RunError::Internal(format!("source entry count exceeds {MAX_SOURCE_FILES_PER_RECORD}")));
        }
        children
            .try_reserve(1)
            .map_err(|err| RunError::Internal(format!("reserving source directory entries: {err}")))?;
        children.push(entry.path());
    }
    children.sort();
    assert!(children.len() <= MAX_SOURCE_FILES_PER_RECORD);
    Ok(children)
}

fn reserve_pending_source_paths(pending_paths: &mut Vec<PathBuf>, additional_len: usize) -> Result<(), RunError> {
    let pending_len = pending_paths
        .len()
        .checked_add(additional_len)
        .ok_or_else(|| RunError::Internal("pending source path count overflow".to_string()))?;
    if pending_len > MAX_SOURCE_FILES_PER_RECORD {
        return Err(RunError::Internal(format!("pending source path count exceeds {MAX_SOURCE_FILES_PER_RECORD}")));
    }
    pending_paths
        .try_reserve(additional_len)
        .map_err(|err| RunError::Internal(format!("reserving pending source paths: {err}")))?;
    Ok(())
}

fn source_file_entries(
    root: &Path,
    current: &Path,
    metadata: &fs::Metadata,
    allow_large_file_chunks: bool,
) -> Result<Vec<SourceFileEntry>, RunError> {
    let relative = safe_relative_path(root, current)?;
    if metadata.file_type().is_symlink() {
        return Ok(vec![symlink_source_file_entry(current, relative)?]);
    }
    if !metadata.is_file() {
        return Err(RunError::Internal(format!("unsupported source file kind at {}", current.display())));
    }
    regular_source_file_entries(current, relative, metadata, allow_large_file_chunks)
}

fn symlink_source_file_entry(current: &Path, relative: String) -> Result<SourceFileEntry, RunError> {
    let target = fs::read_link(current)
        .map_err(|err| RunError::Internal(format!("reading source symlink {}: {err}", current.display())))?;
    let target_text = safe_symlink_target(&target)?;
    let digest = blake3::hash(format!("symlink\0{relative}\0{target_text}").as_bytes());
    Ok(SourceFileEntry {
        path: relative,
        file_type: SourceFileType::Symlink,
        executable: false,
        size: SYMLINK_PAYLOAD_BYTES,
        content_hex: None,
        symlink_target: Some(target_text),
        chunk_index: None,
        chunk_count: None,
        blake3: digest.to_hex().to_string(),
    })
}

fn regular_source_file_entries(
    current: &Path,
    relative: String,
    metadata: &fs::Metadata,
    allow_large_file_chunks: bool,
) -> Result<Vec<SourceFileEntry>, RunError> {
    assert!(metadata.is_file());
    assert!(!relative.is_empty());
    let size_bytes = metadata.len();
    if size_bytes <= MAX_SOURCE_FILE_BYTES {
        let content = fs::read(current)
            .map_err(|err| RunError::Internal(format!("reading source file {}: {err}", current.display())))?;
        return Ok(vec![regular_source_file_entry_from_content(
            relative,
            is_executable(metadata),
            content,
            None,
        )]);
    }
    if !allow_large_file_chunks {
        return Err(RunError::Internal(format!(
            "source file {} is {size_bytes} bytes, limit {MAX_SOURCE_FILE_BYTES}",
            current.display()
        )));
    }
    chunked_source_file_entries(current, relative, metadata, size_bytes)
}

fn regular_source_file_entry_from_content(
    path: String,
    executable: bool,
    content: Vec<u8>,
    chunk: Option<(u32, u32)>,
) -> SourceFileEntry {
    let size = u64::try_from(content.len()).expect("source chunk length fits in u64");
    let digest = blake3::hash(&content).to_hex().to_string();
    let (chunk_index, chunk_count) = chunk.map_or((None, None), |(index, count)| (Some(index), Some(count)));
    SourceFileEntry {
        path,
        file_type: SourceFileType::Regular,
        executable,
        size,
        content_hex: Some(HEXLOWER.encode(&content)),
        symlink_target: None,
        chunk_index,
        chunk_count,
        blake3: digest,
    }
}

fn source_file_chunk_sizes(size_bytes: u64, chunk_size_bytes_max: u64) -> Result<Vec<u64>, RunError> {
    if size_bytes == 0 || chunk_size_bytes_max == 0 {
        return Err(RunError::Internal("source file chunk sizes require positive inputs".to_string()));
    }
    let chunk_count = size_bytes
        .checked_add(chunk_size_bytes_max - 1)
        .ok_or_else(|| RunError::Internal("source file chunk count overflow".to_string()))?
        / chunk_size_bytes_max;
    let chunk_count_usize = usize::try_from(chunk_count)
        .map_err(|_| RunError::Internal("source file chunk count does not fit in usize".to_string()))?;
    if chunk_count_usize > MAX_SOURCE_FILES_PER_RECORD {
        return Err(RunError::Internal(format!("source file chunk count exceeds {MAX_SOURCE_FILES_PER_RECORD}")));
    }
    let mut sizes = Vec::with_capacity(chunk_count_usize);
    let mut remaining_bytes = size_bytes;
    for _ in 0..chunk_count_usize {
        let chunk_size = remaining_bytes.min(chunk_size_bytes_max);
        sizes.push(chunk_size);
        remaining_bytes = remaining_bytes.saturating_sub(chunk_size);
    }
    assert_eq!(remaining_bytes, 0);
    Ok(sizes)
}

fn chunked_source_file_entries(
    current: &Path,
    relative: String,
    metadata: &fs::Metadata,
    size_bytes: u64,
) -> Result<Vec<SourceFileEntry>, RunError> {
    let chunk_sizes = source_file_chunk_sizes(size_bytes, MAX_SOURCE_FILE_BYTES)?;
    let chunk_count = u32::try_from(chunk_sizes.len())
        .map_err(|_| RunError::Internal(format!("source file chunk count overflow for {}", current.display())))?;
    if chunk_count < MIN_SOURCE_FILE_CHUNK_COUNT {
        return Err(RunError::Internal(format!("source file chunk count is invalid for {}", current.display())));
    }
    let mut input = fs::File::open(current)
        .map_err(|err| RunError::Internal(format!("opening source file {}: {err}", current.display())))?;
    let mut entries = Vec::with_capacity(chunk_sizes.len());
    for (chunk_index, chunk_size) in chunk_sizes.into_iter().enumerate() {
        let chunk_index = u32::try_from(chunk_index)
            .map_err(|_| RunError::Internal(format!("source file chunk index overflow for {}", current.display())))?;
        let mut content = vec![0; usize::try_from(chunk_size).expect("bounded source chunk size fits in usize")];
        input
            .read_exact(&mut content)
            .map_err(|err| RunError::Internal(format!("reading source file chunk {}: {err}", current.display())))?;
        entries.push(regular_source_file_entry_from_content(
            relative.clone(),
            is_executable(metadata),
            content,
            Some((chunk_index, chunk_count)),
        ));
    }
    let mut trailing = [0u8; 1];
    if input
        .read(&mut trailing)
        .map_err(|err| RunError::Internal(format!("checking source file end {}: {err}", current.display())))?
        != 0
    {
        return Err(RunError::Internal(format!("source file {} grew during chunking", current.display())));
    }
    Ok(entries)
}

fn append_source_file_entry(collection: &mut SourceEntryCollection, file: SourceFileEntry) -> Result<(), RunError> {
    if collection.files.len() >= MAX_SOURCE_FILES_PER_RECORD {
        return Err(RunError::Internal(format!("source file count exceeds {MAX_SOURCE_FILES_PER_RECORD}")));
    }
    collection.payload_bytes = collection
        .payload_bytes
        .checked_add(file.size)
        .ok_or_else(|| RunError::Internal("source payload byte count overflow".to_string()))?;
    if collection.payload_bytes > MAX_SOURCE_TOTAL_BYTES {
        return Err(RunError::Internal(format!("source payload bytes exceed {MAX_SOURCE_TOTAL_BYTES}")));
    }
    collection
        .files
        .try_reserve(1)
        .map_err(|err| RunError::Internal(format!("reserving source file entry: {err}")))?;
    collection.files.push(file);
    assert!(collection.files.len() <= MAX_SOURCE_FILES_PER_RECORD);
    assert!(collection.payload_bytes <= MAX_SOURCE_TOTAL_BYTES);
    Ok(())
}

fn safe_relative_path(root: &Path, current: &Path) -> Result<String, RunError> {
    let relative = current
        .strip_prefix(root)
        .map_err(|err| RunError::Internal(format!("source path escaped root: {err}")))?;
    let text = relative
        .to_str()
        .ok_or_else(|| RunError::Internal(format!("source path is not UTF-8: {}", current.display())))?;
    validate_source_relative_path_text(text)?;
    Ok(text.to_string())
}

fn validate_source_relative_path_text(text: &str) -> Result<(), RunError> {
    if text.is_empty() {
        return Err(RunError::Internal(format!("unsafe source relative path '{text}'")));
    }
    if text.starts_with('/') {
        return Err(RunError::Internal(format!("unsafe source relative path '{text}'")));
    }
    if text.contains('\\') {
        return Err(RunError::Internal(format!("unsafe source relative path '{text}'")));
    }
    for component in text.split('/') {
        if component.is_empty() || matches!(component, "." | "..") {
            return Err(RunError::Internal(format!("unsafe source relative path '{text}'")));
        }
    }
    assert!(!text.is_empty());
    assert!(!text.starts_with('/'));
    Ok(())
}

fn safe_symlink_target(target: &Path) -> Result<String, RunError> {
    let target_text = target
        .to_str()
        .ok_or_else(|| RunError::Internal(format!("symlink target is not UTF-8: {}", target.display())))?;
    validate_symlink_target_text(target_text)?;
    Ok(target_text.to_string())
}

#[cfg(unix)]
fn is_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    const UNIX_EXECUTE_BITS: u32 = 0o111;
    metadata.permissions().mode() & UNIX_EXECUTE_BITS != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &fs::Metadata) -> bool {
    false
}

fn validate_identity(identity: &str) -> Result<(), RunError> {
    if identity.is_empty() || identity.len() > MAX_SOURCE_ID_BYTES {
        return Err(RunError::Internal(format!("invalid source identity length for '{identity}'")));
    }
    if identity.contains('\0') || identity.contains('/') || identity.contains("..") {
        return Err(RunError::Internal(format!("unsafe source identity '{identity}'")));
    }
    Ok(())
}

fn validate_adapter_metadata(adapter: Option<&SourceAdapterMetadata>) -> Result<(), RunError> {
    let Some(adapter) = adapter else { return Ok(()) };
    let rendered = serde_json::to_vec(adapter)
        .map_err(|err| RunError::Internal(format!("serializing adapter metadata: {err}")))?;
    if rendered.len() > MAX_ADAPTER_METADATA_BYTES {
        return Err(RunError::Internal(format!("adapter metadata exceeds {MAX_ADAPTER_METADATA_BYTES} bytes")));
    }
    if adapter.adapter.is_empty() {
        return Err(RunError::Internal("adapter metadata missing lock/offline/generated-source identity".to_string()));
    }
    if adapter.lock_identity.is_empty() {
        return Err(RunError::Internal("adapter metadata missing lock/offline/generated-source identity".to_string()));
    }
    if adapter.offline_control.is_empty() {
        return Err(RunError::Internal("adapter metadata missing lock/offline/generated-source identity".to_string()));
    }
    if adapter.generated_source_boundary.is_empty() {
        return Err(RunError::Internal("adapter metadata missing lock/offline/generated-source identity".to_string()));
    }
    assert!(!adapter.adapter.is_empty());
    assert!(!adapter.lock_identity.is_empty());
    Ok(())
}

pub(crate) fn record_store_prefix(kind: &SourceRecordKind, store_prefix: &str) -> Option<String> {
    match kind {
        SourceRecordKind::ProviderManifest | SourceRecordKind::ToolchainSourceRoot => Some(store_prefix.to_string()),
        _ => None,
    }
}

fn digest_source_entries(files: &[SourceFileEntry]) -> Result<String, RunError> {
    let mut hasher = blake3::Hasher::new();
    hash_source_entries(&mut hasher, files)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn hash_source_entries(hasher: &mut blake3::Hasher, files: &[SourceFileEntry]) -> Result<(), RunError> {
    for file in files {
        let encoded =
            serde_json::to_vec(file).map_err(|err| RunError::Internal(format!("serializing source entry: {err}")))?;
        hasher.update(&encoded);
        hasher.update(b"\n");
    }
    Ok(())
}

pub(crate) fn digest_manifest_without_digest(manifest: &SourceBundleManifest) -> Result<String, RunError> {
    #[derive(Serialize)]
    struct DigestView<'a> {
        format: &'a str,
        version: u32,
        store_prefix: &'a str,
        roots: &'a [String],
        records: &'a [SourceRecord],
        manifest_blake3: &'static str,
        non_claim: &'a str,
    }

    let view = DigestView {
        format: &manifest.format,
        version: manifest.version,
        store_prefix: &manifest.store_prefix,
        roots: &manifest.roots,
        records: &manifest.records,
        manifest_blake3: "",
        non_claim: &manifest.non_claim,
    };
    let mut hasher = blake3::Hasher::new();
    serde_json::to_writer(Blake3Writer(&mut hasher), &view)
        .map_err(|error| RunError::Internal(format!("serializing source manifest for digest: {error}")))?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn digest_virtual_source_record(
    kind: &SourceRecordKind,
    metadata: &BTreeMap<String, String>,
) -> Result<String, RunError> {
    let encoded = serde_json::to_vec(&(kind, metadata))
        .map_err(|err| RunError::Internal(format!("serializing source record metadata: {err}")))?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

pub(crate) fn digest_source_record_content(
    kind: &SourceRecordKind,
    metadata: &BTreeMap<String, String>,
    files: &[SourceFileEntry],
) -> Result<String, RunError> {
    assert!(metadata.len() <= MAX_SOURCE_RECORD_METADATA_BYTES);
    assert!(files.len() <= MAX_SOURCE_FILES_PER_RECORD);
    if metadata.is_empty() {
        return digest_source_entries(files);
    }
    if files.is_empty() {
        return digest_virtual_source_record(kind, metadata);
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(RECORD_CONTENT_KIND_MARKER);
    let encoded_kind =
        serde_json::to_vec(kind).map_err(|err| RunError::Internal(format!("serializing source record kind: {err}")))?;
    hasher.update(&encoded_kind);
    hasher.update(b"\n");
    hasher.update(RECORD_CONTENT_METADATA_MARKER);
    let encoded_metadata = serde_json::to_vec(metadata)
        .map_err(|err| RunError::Internal(format!("serializing source record metadata: {err}")))?;
    hasher.update(&encoded_metadata);
    hasher.update(b"\n");
    hasher.update(RECORD_CONTENT_FILES_MARKER);
    hash_source_entries(&mut hasher, files)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn digest_attested_store_path_record(
    kind: &SourceRecordKind,
    metadata: &BTreeMap<String, String>,
    attestation: &StorePathAttestation,
) -> Result<String, RunError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(RECORD_CONTENT_STORE_ATTESTATION_MARKER);
    serde_json::to_writer(Blake3Writer(&mut hasher), &(kind, metadata, attestation))
        .map_err(|error| RunError::Internal(format!("serializing store-path attestation: {error}")))?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// How deeply `validate_manifest` checks regular-file payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManifestPayloadValidation {
    /// Decode every regular-file payload and verify size and BLAKE3 digest.
    /// Required at untrusted-input boundaries such as `read_source_bundle`.
    VerifyPayloads,
    /// Skip payload decode and digest checks; structural checks still run.
    /// Only valid for manifests that already passed `VerifyPayloads` or were
    /// constructed in-process by the planner from verified inputs.
    StructureOnly,
}

pub(crate) fn validate_manifest(manifest: &SourceBundleManifest) -> Result<(), RunError> {
    validate_manifest_with_payload_mode(manifest, ManifestPayloadValidation::VerifyPayloads)
}

pub(crate) fn validate_manifest_with_payload_mode(
    manifest: &SourceBundleManifest,
    payload_mode: ManifestPayloadValidation,
) -> Result<(), RunError> {
    if manifest.format != SOURCE_BUNDLE_FORMAT {
        return Err(RunError::Internal(format!("unsupported source bundle format {}", manifest.format)));
    }
    if manifest.version != SOURCE_BUNDLE_VERSION {
        return Err(RunError::Internal(format!("unsupported source bundle version {}", manifest.version)));
    }
    if manifest.records.len() > MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("source bundle records exceed {MAX_SOURCE_RECORDS}")));
    }
    if manifest.non_claim != SOURCE_BUNDLE_NON_CLAIM {
        return Err(RunError::Internal("source bundle non-claim boundary mismatch".to_string()));
    }
    assert_eq!(manifest.format, SOURCE_BUNDLE_FORMAT);
    assert_eq!(manifest.version, SOURCE_BUNDLE_VERSION);
    validate_manifest_roots(manifest)?;
    validate_manifest_record_order(&manifest.records)?;
    validate_manifest_store_prefix(manifest)?;
    reject_duplicate_records(&manifest.records, payload_mode)?;
    let expected = digest_manifest_without_digest(manifest)?;
    if expected != manifest.manifest_blake3 {
        return Err(RunError::Internal("source bundle manifest digest mismatch".to_string()));
    }
    Ok(())
}

fn normalize_source_records(mut records: Vec<SourceRecord>) -> Result<Vec<SourceRecord>, RunError> {
    records.sort_by_key(record_sort_key);
    let mut normalized = Vec::<SourceRecord>::with_capacity(records.len());
    for record in records {
        validate_source_record(&record, ManifestPayloadValidation::VerifyPayloads)?;
        let key = record_sort_key(&record);
        if let Some(previous) = normalized.last()
            && record_sort_key(previous) == key
        {
            if previous == &record {
                continue;
            }
            return Err(RunError::Internal(format!("conflicting duplicate source record {key}")));
        }
        normalized.push(record);
    }
    Ok(normalized)
}

fn validate_manifest_roots(manifest: &SourceBundleManifest) -> Result<(), RunError> {
    let expected_roots = manifest.records.iter().map(|record| record.identity.clone()).collect::<Vec<_>>();
    if manifest.roots != expected_roots {
        return Err(RunError::Internal("source bundle roots do not match canonical record order".to_string()));
    }
    Ok(())
}

fn validate_manifest_record_order(records: &[SourceRecord]) -> Result<(), RunError> {
    let mut previous_key: Option<String> = None;
    for record in records {
        let current_key = record_sort_key(record);
        if let Some(previous_key) = previous_key.as_ref()
            && previous_key > &current_key
        {
            return Err(RunError::Internal("source bundle records are not in canonical order".to_string()));
        }
        previous_key = Some(current_key);
    }
    Ok(())
}

fn validate_manifest_store_prefix(manifest: &SourceBundleManifest) -> Result<(), RunError> {
    if !manifest.store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!("store prefix must be absolute: {}", manifest.store_prefix)));
    }
    for record in &manifest.records {
        let expected = record_store_prefix(&record.kind, &manifest.store_prefix);
        if record.store_prefix != expected {
            return Err(RunError::Internal(format!("source record {} store prefix mismatch", record.identity)));
        }
    }
    Ok(())
}

fn reject_duplicate_records(records: &[SourceRecord], payload_mode: ManifestPayloadValidation) -> Result<(), RunError> {
    let mut seen = BTreeSet::new();
    for record in records {
        validate_source_record(record, payload_mode)?;
        let key = record_sort_key(record);
        if !seen.insert(key.clone()) {
            return Err(RunError::Internal(format!("duplicate source record {key}")));
        }
    }
    Ok(())
}

fn validate_source_record(record: &SourceRecord, payload_mode: ManifestPayloadValidation) -> Result<(), RunError> {
    validate_identity(&record.identity)?;
    validate_adapter_metadata(record.adapter.as_ref())?;
    validate_source_record_payload_encoding(record)?;
    let rendered_metadata = serde_json::to_vec(&record.metadata)
        .map_err(|err| RunError::Internal(format!("serializing source metadata: {err}")))?;
    if rendered_metadata.len() > MAX_SOURCE_RECORD_METADATA_BYTES {
        return Err(RunError::Internal(format!(
            "source record metadata exceeds {MAX_SOURCE_RECORD_METADATA_BYTES} bytes"
        )));
    }
    validate_source_record_files(record, payload_mode)?;
    // Typed provenance is optional for legacy bytes, but explicit facts must
    // satisfy the same admission boundary during export, verify, and import.
    crate::source_observation::observation_for_record(record)?;
    let expected_digest = if let Some(attestation) = &record.store_path_attestation {
        validate_store_path_attestation(record, attestation)?;
        digest_attested_store_path_record(&record.kind, &record.metadata, attestation)?
    } else {
        digest_source_record_content(&record.kind, &record.metadata, &record.files)?
    };
    if expected_digest != record.content_blake3 {
        return Err(RunError::Internal(format!("source record {} content digest mismatch", record.identity)));
    }
    Ok(())
}

fn validate_store_path_attestation(record: &SourceRecord, attestation: &StorePathAttestation) -> Result<(), RunError> {
    if record.kind != SourceRecordKind::ToolchainSourceRoot
        || !record.files.is_empty()
        || record.payload_bytes != 0
        || record.adapter.is_some()
        || record.metadata.len() != 2
        || record.metadata.get(RECORD_METADATA_SOURCE_KIND_KEY).map(String::as_str) != Some("pre-existing-store-path")
        || record.metadata.get(RECORD_METADATA_STORE_PATH_KEY).map(String::as_str)
            != Some(attestation.logical_store_path.as_str())
    {
        return Err(RunError::Internal(
            "store-path attestation must bind one declared toolchain source root".to_string(),
        ));
    }
    let prefix = record
        .store_prefix
        .as_deref()
        .ok_or_else(|| RunError::Internal("store-path attestation has no store prefix".to_string()))?;
    nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(
        attestation.logical_store_path.as_bytes(),
        prefix,
    )
    .map_err(|error| RunError::Internal(format!("invalid attested store path: {error}")))?;
    let expected_identity =
        format!("{DERIVED_STORE_PATH_ID_PREFIX}-{}", digest_virtual_source_record(&record.kind, &record.metadata)?,);
    if record.identity != expected_identity
        || attestation.nar_size == 0
        || attestation.nar_size > MAX_SOURCE_TOTAL_BYTES
        || attestation.nar_sha256.len() != NAR_SHA256_HEX_BYTES
        || !attestation.nar_sha256.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        || attestation.signed_fingerprint_blake3.len() != BLAKE3_HEX_BYTES
        || !attestation
            .signed_fingerprint_blake3
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(RunError::Internal("store-path attestation identity or NAR bounds differ".to_string()));
    }
    Ok(())
}

fn validate_source_record_payload_encoding(record: &SourceRecord) -> Result<(), RunError> {
    let Some(encoding) = record.metadata.get(RECORD_METADATA_PAYLOAD_ENCODING_KEY) else {
        return Ok(());
    };
    if encoding != TARBALL_ARCHIVE_PAYLOAD_ENCODING {
        return Err(RunError::Internal(format!("source record {} has unsupported payload encoding", record.identity)));
    }
    let is_tarball_fetch = matches!(record.kind, SourceRecordKind::FixedUrl | SourceRecordKind::BootstrapArchive)
        && record.metadata.get(FETCH_ENV_UNPACK_KEY).map(String::as_str) == Some("1")
        && record.metadata.contains_key(RECORD_METADATA_URL_KEY);
    if !is_tarball_fetch {
        return Err(RunError::Internal(format!(
            "source record {} uses tarball archive encoding outside a tarball fetch",
            record.identity
        )));
    }
    Ok(())
}

fn source_record_uses_tarball_archive_payload(record: &SourceRecord) -> bool {
    record.metadata.get(RECORD_METADATA_PAYLOAD_ENCODING_KEY).map(String::as_str)
        == Some(TARBALL_ARCHIVE_PAYLOAD_ENCODING)
}

fn validate_source_record_files(
    record: &SourceRecord,
    payload_mode: ManifestPayloadValidation,
) -> Result<(), RunError> {
    let mut total_bytes = 0u64;
    let mut case_folded_paths = BTreeMap::<String, String>::new();
    let mut previous_key: Option<(&str, Option<u32>)> = None;
    let requires_case_sensitive_paths = matches!(record.kind, SourceRecordKind::BootstrapArchive);
    for file in &record.files {
        validate_source_file_entry(file, payload_mode)?;
        let current_key = (file.path.as_str(), file.chunk_index);
        if previous_key.is_some_and(|previous| previous > current_key) {
            return Err(RunError::Internal(format!(
                "source record {} files are not in canonical order",
                record.identity
            )));
        }
        previous_key = Some(current_key);
        let case_key = file.path.to_lowercase();
        if let Some(first_path) = case_folded_paths.get(&case_key) {
            let is_exact_path = first_path == &file.path;
            if !is_exact_path && !requires_case_sensitive_paths {
                return Err(RunError::Internal(format!("source record {} has a path case collision", record.identity)));
            }
        } else {
            case_folded_paths.insert(case_key, file.path.clone());
        }
        total_bytes = total_bytes.checked_add(file.size).ok_or_else(|| {
            RunError::Internal(format!("source record {} payload byte count overflow", record.identity))
        })?;
    }
    validate_source_file_chunk_sequences(record)?;
    validate_no_symlink_descendants(record)?;
    if total_bytes != record.payload_bytes {
        return Err(RunError::Internal(format!("source record {} payload byte count mismatch", record.identity)));
    }
    Ok(())
}

fn validate_source_file_chunk_sequences(record: &SourceRecord) -> Result<(), RunError> {
    let mut group_start = 0usize;
    while group_start < record.files.len() {
        let path = record.files[group_start].path.as_str();
        let mut group_end = group_start + 1;
        while group_end < record.files.len() && record.files[group_end].path == path {
            group_end += 1;
        }
        validate_source_file_chunk_group(record, &record.files[group_start..group_end])?;
        group_start = group_end;
    }
    Ok(())
}

fn validate_source_file_chunk_group(record: &SourceRecord, files: &[SourceFileEntry]) -> Result<(), RunError> {
    assert!(!files.is_empty());
    let path = files[0].path.as_str();
    if files.len() == 1 && files[0].chunk_index.is_none() && files[0].chunk_count.is_none() {
        return Ok(());
    }
    let chunk_count = u32::try_from(files.len()).map_err(|_| {
        RunError::Internal(format!("source record {} chunk count overflow for {path}", record.identity))
    })?;
    if chunk_count < MIN_SOURCE_FILE_CHUNK_COUNT {
        return Err(RunError::Internal(format!(
            "source record {} has invalid chunk count for {path}",
            record.identity
        )));
    }
    let executable = files[0].executable;
    let mut logical_size_bytes = 0u64;
    for (expected_index, file) in files.iter().enumerate() {
        let expected_index = u32::try_from(expected_index).map_err(|_| {
            RunError::Internal(format!("source record {} chunk index overflow for {path}", record.identity))
        })?;
        let is_final_chunk = expected_index.checked_add(1) == Some(chunk_count);
        let invalid_chunk_size = file.size == 0 || (!is_final_chunk && file.size != MAX_SOURCE_FILE_BYTES);
        if file.file_type != SourceFileType::Regular
            || file.chunk_index != Some(expected_index)
            || file.chunk_count != Some(chunk_count)
            || file.executable != executable
            || invalid_chunk_size
        {
            return Err(RunError::Internal(format!(
                "source record {} has a non-canonical chunk sequence for {path}",
                record.identity
            )));
        }
        logical_size_bytes = logical_size_bytes.checked_add(file.size).ok_or_else(|| {
            RunError::Internal(format!("source record {} chunk size overflow for {path}", record.identity))
        })?;
    }
    if logical_size_bytes <= MAX_SOURCE_FILE_BYTES {
        return Err(RunError::Internal(format!("source record {} has unnecessary chunks for {path}", record.identity)));
    }
    Ok(())
}

fn validate_no_symlink_descendants(record: &SourceRecord) -> Result<(), RunError> {
    assert!(record.files.len() <= MAX_SOURCE_FILES_PER_RECORD);
    assert!(!record.identity.is_empty());
    let symlink_paths = record
        .files
        .iter()
        .filter(|file| matches!(file.file_type, SourceFileType::Symlink))
        .map(|file| file.path.as_str())
        .collect::<BTreeSet<_>>();
    for file in &record.files {
        let mut ancestor = file.path.as_str();
        while let Some((parent, _name)) = ancestor.rsplit_once('/') {
            if symlink_paths.contains(parent) {
                return Err(RunError::Internal(format!(
                    "source record {} has file {} below symlink {}",
                    record.identity, file.path, parent
                )));
            }
            ancestor = parent;
        }
    }
    Ok(())
}

fn validate_source_file_entry(file: &SourceFileEntry, payload_mode: ManifestPayloadValidation) -> Result<(), RunError> {
    validate_source_entry_path(&file.path)?;
    validate_blake3_hex(Blake3HexValidation {
        value: &file.blake3,
        label: "source file digest",
    })?;
    match file.file_type {
        SourceFileType::Regular => validate_regular_file_entry(file, payload_mode),
        SourceFileType::Symlink => validate_symlink_file_entry(file),
    }
}

fn validate_source_entry_path(path: &str) -> Result<(), RunError> {
    validate_source_relative_path_text(path)
}

fn validate_regular_file_entry(
    file: &SourceFileEntry,
    payload_mode: ManifestPayloadValidation,
) -> Result<(), RunError> {
    if file.symlink_target.is_some() {
        return Err(RunError::Internal(format!("regular source file {} carries a symlink target", file.path)));
    }
    if file.size > MAX_SOURCE_FILE_BYTES {
        return Err(RunError::Internal(format!(
            "regular source file entry {} exceeds {MAX_SOURCE_FILE_BYTES} bytes",
            file.path
        )));
    }
    if file.chunk_index.is_some() != file.chunk_count.is_some() {
        return Err(RunError::Internal(format!("regular source file {} has incomplete chunk metadata", file.path)));
    }
    if payload_mode == ManifestPayloadValidation::StructureOnly {
        return Ok(());
    }
    let content = decode_regular_file_content(file)?;
    let content_len = u64::try_from(content.len())
        .map_err(|_| RunError::Internal(format!("regular source file {} length does not fit in u64", file.path)))?;
    if content_len != file.size {
        return Err(RunError::Internal(format!("regular source file {} size mismatch", file.path)));
    }
    let expected = blake3::hash(&content).to_hex().to_string();
    if expected != file.blake3 {
        return Err(RunError::Internal(format!("regular source file {} digest mismatch", file.path)));
    }
    Ok(())
}

fn decode_regular_file_content(file: &SourceFileEntry) -> Result<Vec<u8>, RunError> {
    let content_hex = file
        .content_hex
        .as_ref()
        .ok_or_else(|| RunError::Internal(format!("regular source file {} is missing payload bytes", file.path)))?;
    HEXLOWER.decode(content_hex.as_bytes()).map_err(|err| {
        RunError::Internal(format!("regular source file {} has invalid lowercase hex payload: {err}", file.path))
    })
}

fn validate_symlink_file_entry(file: &SourceFileEntry) -> Result<(), RunError> {
    if file.chunk_index.is_some() || file.chunk_count.is_some() {
        return Err(RunError::Internal(format!("symlink source file {} carries chunk metadata", file.path)));
    }
    if file.content_hex.is_some() {
        return Err(RunError::Internal(format!("symlink source file {} carries payload bytes", file.path)));
    }
    if file.executable {
        return Err(RunError::Internal(format!("symlink source file {} cannot be executable", file.path)));
    }
    if file.size != SYMLINK_PAYLOAD_BYTES {
        return Err(RunError::Internal(format!("symlink source file {} size mismatch", file.path)));
    }
    assert!(file.content_hex.is_none());
    assert!(!file.executable);
    let target = file
        .symlink_target
        .as_ref()
        .ok_or_else(|| RunError::Internal(format!("symlink source file {} is missing target", file.path)))?;
    validate_symlink_target_text(target)?;
    let expected = blake3::hash(format!("symlink\0{}\0{target}", file.path).as_bytes()).to_hex().to_string();
    if expected != file.blake3 {
        return Err(RunError::Internal(format!("symlink source file {} digest mismatch", file.path)));
    }
    Ok(())
}

fn validate_symlink_target_text(target: &str) -> Result<(), RunError> {
    if target.starts_with('/') || target.contains("..") || target.is_empty() {
        return Err(RunError::Internal(format!("unsafe source symlink target '{target}'")));
    }
    Ok(())
}

fn validate_blake3_hex(request: Blake3HexValidation<'_>) -> Result<(), RunError> {
    if request.value.len() != BLAKE3_HEX_BYTES {
        return Err(RunError::Internal(format!("{} must be {BLAKE3_HEX_BYTES} lowercase hex bytes", request.label)));
    }
    HEXLOWER
        .decode(request.value.as_bytes())
        .map_err(|err| RunError::Internal(format!("{} must be lowercase hex: {err}", request.label)))?;
    Ok(())
}

fn record_sort_key(record: &SourceRecord) -> String {
    format!("{:?}:{}", record.kind, record.identity)
}

fn summary_for_record(record: &SourceRecord) -> Result<SourceRecordSummary, RunError> {
    Ok(SourceRecordSummary {
        kind: record.kind.clone(),
        identity: record.identity.clone(),
        payload_bytes: record.payload_bytes,
        content_blake3: record.content_blake3.clone(),
        file_count: checked_u32(record.files.len(), "source file count")?,
    })
}

fn classify_source_state(
    missing: &[String],
    stale: &[String],
    unsupported: &[String],
    untrusted: &[String],
) -> SourceReadiness {
    if !unsupported.is_empty() {
        return SourceReadiness::Unsupported;
    }
    if !stale.is_empty() {
        return SourceReadiness::Stale;
    }
    if !untrusted.is_empty() {
        return SourceReadiness::Untrusted;
    }
    if !missing.is_empty() {
        return SourceReadiness::Missing;
    }
    SourceReadiness::Ready
}

fn classify_offline_preflight(
    manifest: &SourceBundleManifest,
    available_sources: &[SourceRecord],
    pinned_sources: &[SourceRecord],
    state_dir: &Path,
    trust: Option<&SourceStoreTrust<'_>>,
) -> Result<SourceOfflinePreflightReport, RunError> {
    validate_manifest(manifest)?;
    assert!(manifest.records.len() <= MAX_SOURCE_RECORDS);
    assert_eq!(manifest.non_claim, SOURCE_BUNDLE_NON_CLAIM);
    let manifest_entries = manifest.records.len();
    let mut matching_sources = Vec::with_capacity(manifest_entries);
    let mut missing_source_ids = Vec::with_capacity(manifest_entries);
    let mut stale_source_ids = Vec::with_capacity(manifest_entries);
    let mut rejected_adapter_ids = Vec::with_capacity(manifest_entries);
    let mut untrusted_source_ids = Vec::with_capacity(manifest_entries);
    let mut network_required_source_ids = Vec::with_capacity(manifest_entries);
    let mut unpinned_source_ids = Vec::with_capacity(manifest_entries);
    let mut summaries = Vec::with_capacity(manifest_entries);
    for expected in &manifest.records {
        summaries.push(summary_for_record(expected)?);
        classify_adapter_readiness(expected, &mut rejected_adapter_ids, &mut untrusted_source_ids);
        let stored_record = find_matching_source_record(expected, available_sources);
        if source_record_requires_network(expected, stored_record) {
            network_required_source_ids.push(expected.identity.clone());
            continue;
        }
        let Some(stored_record) = stored_record else {
            missing_source_ids.push(expected.identity.clone());
            continue;
        };
        if source_record_is_stale_for_preflight(expected, stored_record) {
            stale_source_ids.push(expected.identity.clone());
            continue;
        }
        if expected.kind == SourceRecordKind::ToolchainSourceRoot
            && expected.metadata.get(RECORD_METADATA_SOURCE_KIND_KEY).map(String::as_str)
                == Some("pre-existing-store-path")
        {
            if let Some(attestation) = &stored_record.store_path_attestation {
                let Some(trust) = trust else {
                    untrusted_source_ids.push(expected.identity.clone());
                    continue;
                };
                match verify_signed_store_root(
                    &attestation.logical_store_path,
                    state_dir,
                    &manifest.store_prefix,
                    trust,
                ) {
                    Ok(observed) if observed == *attestation => {}
                    _ => {
                        untrusted_source_ids.push(expected.identity.clone());
                        continue;
                    }
                }
            } else if stored_record.files.is_empty() {
                missing_source_ids.push(expected.identity.clone());
                continue;
            }
        }
        if !source_record_is_pinned(expected, stored_record, pinned_sources) {
            unpinned_source_ids.push(expected.identity.clone());
        }
        matching_sources.push(stored_record.clone());
    }
    let blockers = OfflineBlockerSets {
        missing_ids: &missing_source_ids,
        stale_ids: &stale_source_ids,
        unsupported_ids: &rejected_adapter_ids,
        untrusted_ids: &untrusted_source_ids,
        network_required_ids: &network_required_source_ids,
        unpinned_ids: &unpinned_source_ids,
    };
    let ready_class = classify_offline_preflight_state(&blockers);
    let next_actions = offline_preflight_next_actions(&blockers);
    Ok(SourceOfflinePreflightReport {
        format: SOURCE_OFFLINE_PREFLIGHT_FORMAT,
        manifest_blake3: Some(manifest.manifest_blake3.clone()),
        source_state_blake3: digest_offline_preflight_state(Some(&manifest.manifest_blake3), &matching_sources)?,
        ready_class,
        record_count: checked_u32(manifest_entries, "source preflight record count")?,
        missing_records: missing_source_ids,
        stale_records: stale_source_ids,
        unsupported_records: rejected_adapter_ids,
        untrusted_records: untrusted_source_ids,
        network_required_records: network_required_source_ids,
        unpinned_records: unpinned_source_ids,
        next_actions,
        records: summaries,
        non_claim: SOURCE_BUNDLE_NON_CLAIM,
    })
}

fn empty_offline_preflight_report() -> Result<SourceOfflinePreflightReport, RunError> {
    Ok(SourceOfflinePreflightReport {
        format: SOURCE_OFFLINE_PREFLIGHT_FORMAT,
        manifest_blake3: None,
        source_state_blake3: blake3::hash(SOURCE_OFFLINE_PREFLIGHT_EMPTY_MARKER).to_hex().to_string(),
        ready_class: SourceReadiness::Ready,
        record_count: 0,
        missing_records: Vec::new(),
        stale_records: Vec::new(),
        unsupported_records: Vec::new(),
        untrusted_records: Vec::new(),
        network_required_records: Vec::new(),
        unpinned_records: Vec::new(),
        next_actions: Vec::new(),
        records: Vec::new(),
        non_claim: SOURCE_BUNDLE_NON_CLAIM,
    })
}

fn classify_offline_preflight_state(blockers: &OfflineBlockerSets<'_>) -> SourceReadiness {
    assert!(blockers.missing_ids.len() <= MAX_SOURCE_RECORDS);
    assert!(blockers.stale_ids.len() <= MAX_SOURCE_RECORDS);
    if !blockers.unsupported_ids.is_empty() {
        return SourceReadiness::Unsupported;
    }
    if !blockers.stale_ids.is_empty() {
        return SourceReadiness::Stale;
    }
    if !blockers.untrusted_ids.is_empty() {
        return SourceReadiness::Untrusted;
    }
    if !blockers.network_required_ids.is_empty() {
        return SourceReadiness::NetworkRequired;
    }
    if !blockers.missing_ids.is_empty() {
        return SourceReadiness::Missing;
    }
    if !blockers.unpinned_ids.is_empty() {
        return SourceReadiness::Unpinned;
    }
    SourceReadiness::Ready
}

fn offline_preflight_next_actions(blockers: &OfflineBlockerSets<'_>) -> Vec<SourceOfflinePreflightNextAction> {
    let rules = [
        OfflineNextActionRule {
            is_enabled: !blockers.missing_ids.is_empty(),
            blocker_class: "missing-source-state",
            command_hint: SOURCE_NEXT_ACTION_EXPORT_IMPORT_PIN,
            description: "export, transfer, import, and pin the source bundle for the selected root",
        },
        OfflineNextActionRule {
            is_enabled: !blockers.stale_ids.is_empty(),
            blocker_class: "stale-source-state",
            command_hint: SOURCE_NEXT_ACTION_REEXPORT_IMPORT_PIN,
            description: "refresh stale source state from the current root inputs before retrying offline preflight",
        },
        OfflineNextActionRule {
            is_enabled: !blockers.unsupported_ids.is_empty(),
            blocker_class: "unsupported-source-adapter",
            command_hint: SOURCE_NEXT_ACTION_INSPECT_ADAPTER,
            description: "offline preflight rejects adapters outside the supported source-bundle surface",
        },
        OfflineNextActionRule {
            is_enabled: !blockers.untrusted_ids.is_empty(),
            blocker_class: "untrusted-source-adapter",
            command_hint: SOURCE_NEXT_ACTION_TRUST_PROVENANCE,
            description: "trusted-provenance metadata is required before source readiness can be accepted",
        },
        OfflineNextActionRule {
            is_enabled: !blockers.network_required_ids.is_empty(),
            blocker_class: "network-required-source",
            command_hint: SOURCE_NEXT_ACTION_DECLARE_SOURCE,
            description: "offline mode requires declared local source state instead of live fetches",
        },
        OfflineNextActionRule {
            is_enabled: !blockers.unpinned_ids.is_empty(),
            blocker_class: "unpinned-source-state",
            command_hint: SOURCE_NEXT_ACTION_PIN_IMPORTED,
            description: "pin imported source records before treating source readiness as current evidence",
        },
    ];
    assert_eq!(rules.len(), OFFLINE_BLOCKER_CLASS_COUNT);
    let mut actions = Vec::with_capacity(OFFLINE_BLOCKER_CLASS_COUNT);
    for rule in rules {
        if rule.is_enabled {
            actions.push(SourceOfflinePreflightNextAction {
                blocker_class: rule.blocker_class,
                command_hint: rule.command_hint,
                description: rule.description,
            });
        }
    }
    assert!(actions.len() <= OFFLINE_BLOCKER_CLASS_COUNT);
    actions
}

fn source_record_requires_network(expected: &SourceRecord, imported: Option<&SourceRecord>) -> bool {
    if let Some(imported) = imported
        && !imported.files.is_empty()
    {
        return false;
    }
    if !source_record_is_fetcher_input(expected) {
        return false;
    }
    let Some(url) = expected.metadata.get(RECORD_METADATA_URL_KEY) else {
        return false;
    };
    local_file_url_path(url).is_none()
}

fn classify_adapter_readiness(
    record: &SourceRecord,
    unsupported_records: &mut Vec<String>,
    untrusted_records: &mut Vec<String>,
) {
    if adapter_declares_unsupported(record) {
        unsupported_records.push(record.identity.clone());
    }
    if adapter_declares_untrusted(record) {
        untrusted_records.push(record.identity.clone());
    }
}

fn adapter_declares_unsupported(record: &SourceRecord) -> bool {
    record
        .adapter
        .as_ref()
        .and_then(|adapter| adapter.extra.get(ADAPTER_EXTRA_UNSUPPORTED_KEY))
        .map(String::as_str)
        == Some(ADAPTER_EXTRA_TRUE_VALUE)
}

fn adapter_declares_untrusted(record: &SourceRecord) -> bool {
    record
        .adapter
        .as_ref()
        .and_then(|adapter| adapter.extra.get(ADAPTER_EXTRA_TRUSTED_PROVENANCE_KEY))
        .is_some_and(|value| value != ADAPTER_EXTRA_TRUE_VALUE)
}

fn source_record_is_stale_for_preflight(expected: &SourceRecord, imported: &SourceRecord) -> bool {
    if !source_record_metadata_matches_preflight(expected, imported) {
        return true;
    }
    if expected.files.is_empty() {
        return false;
    }
    expected.content_blake3 != imported.content_blake3 || expected.files != imported.files
}

fn source_record_metadata_matches_preflight(expected: &SourceRecord, imported: &SourceRecord) -> bool {
    expected.kind == imported.kind
        && expected.identity == imported.identity
        && expected.store_prefix == imported.store_prefix
        && expected.adapter == imported.adapter
        && expected.metadata == imported.metadata
}

fn source_record_is_pinned(expected: &SourceRecord, imported: &SourceRecord, pinned_records: &[SourceRecord]) -> bool {
    pinned_records.iter().any(|pinned| {
        source_record_metadata_matches_preflight(expected, pinned) && pinned.content_blake3 == imported.content_blake3
    })
}

fn find_matching_source_record<'a>(expected: &SourceRecord, records: &'a [SourceRecord]) -> Option<&'a SourceRecord> {
    records
        .iter()
        .find(|stored| {
            source_record_metadata_matches_preflight(expected, stored) && stored.store_path_attestation.is_some()
        })
        .or_else(|| {
            records
                .iter()
                .find(|stored| source_record_metadata_matches_preflight(expected, stored) && !stored.files.is_empty())
        })
        .or_else(|| records.iter().find(|stored| source_record_metadata_matches_preflight(expected, stored)))
        .or_else(|| records.iter().find(|stored| stored.identity == expected.identity))
}

fn digest_offline_preflight_state(
    manifest_blake3: Option<&str>,
    matching_records: &[SourceRecord],
) -> Result<String, RunError> {
    let mut records = matching_records.iter().collect::<Vec<_>>();
    records.sort_by_key(|record| record_sort_key(record));
    let mut hasher = blake3::Hasher::new();
    hasher.update(SOURCE_OFFLINE_PREFLIGHT_STATE_MARKER);
    hasher.update(manifest_blake3.unwrap_or("none").as_bytes());
    hasher.update(b"\n");
    for record in records {
        serde_json::to_writer(Blake3Writer(&mut hasher), record)
            .map_err(|error| RunError::Internal(format!("serializing source preflight state: {error}")))?;
        hasher.update(b"\n");
    }
    Ok(hasher.finalize().to_hex().to_string())
}

struct Blake3Writer<'a>(&'a mut blake3::Hasher);

impl Write for Blake3Writer<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn source_records_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(SOURCE_STATE_DIR).join(SOURCE_RECORDS_DIR)
}

fn source_pins_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(SOURCE_STATE_DIR).join(SOURCE_PINS_DIR)
}

fn write_record_atomically(target: &Path, record: &SourceRecord) -> Result<(), RunError> {
    write_json_no_replace(target, record, "source record")
}

fn validate_existing_source_pin(state_dir: &Path, manifest: &SourceBundleManifest) -> Result<bool, RunError> {
    let target = source_pins_dir(state_dir).join(format!("{}.json", manifest.manifest_blake3));
    if !target.exists() {
        return Ok(false);
    }
    let existing = read_source_bundle(&target)?;
    if &existing != manifest {
        return Err(RunError::Internal(format!("source pin identity conflict for {}", manifest.manifest_blake3)));
    }
    Ok(true)
}

fn build_source_record_refs(manifest: &SourceBundleManifest) -> Vec<SourceRecordRef> {
    manifest
        .records
        .iter()
        .map(|record| SourceRecordRef {
            kind: record.kind.clone(),
            identity: record.identity.clone(),
            store_prefix: record.store_prefix.clone(),
            adapter: record.adapter.clone(),
            metadata: record.metadata.clone(),
            payload_bytes: record.payload_bytes,
            content_blake3: record.content_blake3.clone(),
            store_path_attestation: record.store_path_attestation.clone(),
        })
        .collect()
}

fn write_pin_atomically(state_dir: &Path, manifest: &SourceBundleManifest) -> Result<u64, RunError> {
    if validate_existing_source_pin(state_dir, manifest)? {
        return Ok(0);
    }
    let pins_dir = source_pins_dir(state_dir);
    fs::create_dir_all(&pins_dir)
        .map_err(|err| RunError::Internal(format!("creating source pins dir {}: {err}", pins_dir.display())))?;
    let target = pins_dir.join(format!("{}.json", manifest.manifest_blake3));
    let ref_manifest = SourceBundleRefManifest {
        format: SOURCE_BUNDLE_REF_FORMAT.to_string(),
        version: manifest.version,
        store_prefix: manifest.store_prefix.clone(),
        roots: manifest.roots.clone(),
        records_dir: "../records".to_string(),
        records: build_source_record_refs(manifest),
        manifest_blake3: manifest.manifest_blake3.clone(),
        non_claim: manifest.non_claim.clone(),
    };
    write_json_no_replace(&target, &ref_manifest, "source pin")?;
    Ok(fs::metadata(&target).map(|meta| meta.len()).unwrap_or(0))
}

fn write_json_no_replace<T: Serialize>(target: &Path, value: &T, label: &str) -> Result<(), RunError> {
    let parent = target.parent().ok_or_else(|| RunError::Internal(format!("{label} requires a parent")))?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .map_err(|error| RunError::Internal(format!("staging {label}: {error}")))?;
    serde_json::to_writer_pretty(&mut staged, value)
        .map_err(|error| RunError::Internal(format!("serializing {label}: {error}")))?;
    staged
        .write_all(b"\n")
        .and_then(|()| staged.flush())
        .and_then(|()| staged.as_file().sync_all())
        .map_err(|error| RunError::Internal(format!("flushing {label}: {error}")))?;
    staged.persist_noclobber(target).map_err(|error| {
        RunError::Internal(format!("publishing {label} {} without replacement: {error}", target.display()))
    })?;
    Ok(())
}

pub(crate) fn write_json_atomically<T: Serialize>(target: &Path, value: &T, label: &str) -> Result<(), RunError> {
    let tmp = target.with_extension(TEMP_FILE_EXTENSION);
    let file = fs::File::create(&tmp)
        .map_err(|error| RunError::Internal(format!("creating {label} temp {}: {error}", tmp.display())))?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, value)
        .map_err(|error| RunError::Internal(format!("serializing {label}: {error}")))?;
    writer
        .write_all(b"\n")
        .map_err(|error| RunError::Internal(format!("writing {label} temp {}: {error}", tmp.display())))?;
    writer
        .flush()
        .map_err(|error| RunError::Internal(format!("flushing {label} temp {}: {error}", tmp.display())))?;
    fs::rename(&tmp, target)
        .map_err(|error| RunError::Internal(format!("committing {label} {}: {error}", target.display())))
}

fn read_record(path: &Path) -> Result<SourceRecord, RunError> {
    let file = fs::File::open(path)
        .map_err(|error| RunError::Internal(format!("reading source record {}: {error}", path.display())))?;
    let record = serde_json::from_reader(BufReader::new(file))
        .map_err(|error| RunError::Internal(format!("parsing source record {}: {error}", path.display())))?;
    validate_source_record(&record, ManifestPayloadValidation::VerifyPayloads)?;
    Ok(record)
}

fn read_imported_source_records(state_dir: &Path) -> Result<Vec<SourceRecord>, RunError> {
    read_source_records_from_dir(&source_records_dir(state_dir), "source record")
}

fn read_pinned_source_records(state_dir: &Path) -> Result<Vec<SourceRecord>, RunError> {
    let pins_dir = source_pins_dir(state_dir);
    let paths = sorted_json_paths(&pins_dir, "source pin")?;
    assert!(paths.len() <= MAX_SOURCE_RECORDS);
    assert!(pins_dir.starts_with(state_dir));
    let mut records = Vec::new();
    for path in &paths {
        let manifest = read_source_bundle(path)?;
        let additional_len = manifest.records.len();
        let next_len = records
            .len()
            .checked_add(additional_len)
            .ok_or_else(|| RunError::Internal("source pin record count overflow".to_string()))?;
        if next_len > MAX_SOURCE_RECORDS {
            return Err(RunError::Internal(format!("source pin records exceed {MAX_SOURCE_RECORDS}")));
        }
        records
            .try_reserve(additional_len)
            .map_err(|err| RunError::Internal(format!("reserving pinned source records: {err}")))?;
        for record in manifest.records {
            if records.len() >= MAX_SOURCE_RECORDS {
                return Err(RunError::Internal(format!("source pin records exceed {MAX_SOURCE_RECORDS}")));
            }
            records.push(record);
        }
    }
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    Ok(records)
}

fn read_source_records_from_dir(dir: &Path, label: &str) -> Result<Vec<SourceRecord>, RunError> {
    let paths = sorted_json_paths(dir, label)?;
    let mut records = Vec::with_capacity(paths.len());
    for path in &paths {
        records.push(read_record(path)?);
    }
    Ok(records)
}

fn sorted_json_paths(dir: &Path, label: &str) -> Result<Vec<PathBuf>, RunError> {
    match fs::read_dir(dir) {
        Ok(entries) => {
            let mut paths = Vec::with_capacity(MAX_SOURCE_RECORDS);
            for entry in entries {
                let entry =
                    entry.map_err(|err| RunError::Internal(format!("reading {label} dir {}: {err}", dir.display())))?;
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                    if paths.len() >= MAX_SOURCE_RECORDS {
                        return Err(RunError::Internal(format!("{label} count exceeds {MAX_SOURCE_RECORDS}")));
                    }
                    paths.push(path);
                }
            }
            paths.sort();
            Ok(paths)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(RunError::Internal(format!("reading {label} dir {}: {err}", dir.display()))),
    }
}

fn source_fetch_overrides_for_manifest(
    manifest: &SourceBundleManifest,
    available_sources: &[SourceRecord],
    pinned_sources: &[SourceRecord],
    source_state_blake3: &str,
) -> Result<(Vec<crunch_build::FetchSourceOverride>, Vec<tempfile::TempDir>), RunError> {
    let manifest_entries = manifest.records.len();
    let mut overrides = Vec::with_capacity(manifest_entries);
    let mut scratch_dirs = Vec::with_capacity(manifest_entries);
    let mut override_payloads = BTreeMap::new();
    for expected in &manifest.records {
        if !source_record_is_fetcher_input(expected) {
            continue;
        }
        let stored_record = imported_source_record_satisfies_fetcher_input(expected, available_sources, pinned_sources)
            .map_err(|blocker| RunError::Internal(format!("{} for {}", blocker.reason_code(), expected.identity)))?;
        let payload_digest = digest_source_entries(&stored_record.files)?;
        let (source_override, scratch_dir) = source_fetch_override_for_record(stored_record, source_state_blake3)?;
        let override_key = source_fetch_override_key(&source_override);
        if !admit_source_override_mapping(&mut override_payloads, override_key, payload_digest, &source_override.url)? {
            continue;
        }
        overrides.push(source_override);
        scratch_dirs.push(scratch_dir);
    }
    Ok((overrides, scratch_dirs))
}

type SourceOverrideKey = (&'static str, String, Option<String>);

fn admit_source_override_mapping(
    override_payloads: &mut BTreeMap<SourceOverrideKey, String>,
    key: SourceOverrideKey,
    payload_digest: String,
    url: &str,
) -> Result<bool, RunError> {
    if let Some(existing_digest) = override_payloads.get(&key) {
        if existing_digest != &payload_digest {
            return Err(RunError::Internal(format!("conflicting source override mapping for {url}")));
        }
        return Ok(false);
    }
    override_payloads.insert(key, payload_digest);
    assert!(!override_payloads.is_empty());
    debug_assert!(override_payloads.len() <= MAX_SOURCE_RECORDS);
    Ok(true)
}

fn source_fetch_override_key(source_override: &crunch_build::FetchSourceOverride) -> SourceOverrideKey {
    let kind = match source_override.kind {
        crunch_build::FetchSourceOverrideKind::File => "file",
        crunch_build::FetchSourceOverrideKind::Tarball => "tarball",
        crunch_build::FetchSourceOverrideKind::Executable => "executable",
        crunch_build::FetchSourceOverrideKind::Git => "git",
    };
    (kind, source_override.url.clone(), source_override.rev.clone())
}

/// No implicit precedence when a static source bundle and a signed dynamic
/// catalog both claim the same fetch URL/revision.
pub fn merge_source_fetch_overrides(
    mut static_sources: Vec<crunch_build::FetchSourceOverride>,
    dynamic_sources: Vec<crunch_build::FetchSourceOverride>,
) -> Result<Vec<crunch_build::FetchSourceOverride>, RunError> {
    let mut identities = BTreeSet::new();
    for entry in static_sources.iter().chain(&dynamic_sources) {
        let key = source_fetch_override_key(entry);
        if !identities.insert(key) {
            return Err(RunError::Internal(format!(
                "duplicate static and offline vendor source override for {}",
                entry.url,
            )));
        }
    }
    static_sources.extend(dynamic_sources);
    Ok(static_sources)
}

pub(crate) fn source_record_is_fetcher_input(record: &SourceRecord) -> bool {
    matches!(record.kind, SourceRecordKind::FixedUrl | SourceRecordKind::VcsSnapshot)
        || source_record_is_legacy_provider_fetch(record)
}

fn source_record_is_legacy_provider_fetch(record: &SourceRecord) -> bool {
    record.kind == SourceRecordKind::BootstrapArchive
        && record.metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str)
            == Some(crate::bootstrap_source_root::LEGACY_MUSL_CC_URL)
        && record.metadata.get(RECORD_METADATA_HASH_KEY).map(String::as_str)
            == Some(crate::bootstrap_source_root::LEGACY_MUSL_CC_HASH)
}

fn bootstrap_provider_archive_record_matches(record: &SourceRecord, mode: BootstrapSourceBundleMode) -> bool {
    let record_mode = record.metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).map(String::as_str);
    let is_legacy_compatible_mode = record_mode == Some(BootstrapSourceBundleMode::SelfBuildProof.as_str())
        || record_mode == Some(BootstrapSourceBundleMode::FreshCloneInputs.as_str())
        || record_mode == Some(BootstrapSourceBundleMode::FreshCloneFixedPoint.as_str())
        || record_mode == Some(BootstrapSourceBundleMode::FreshCloneLockVendorInputs.as_str())
        || record_mode == Some(BootstrapSourceBundleMode::FreshCloneLockVendorFixedPoint.as_str());
    let is_mode_match = record_mode == Some(mode.as_str())
        || (mode == BootstrapSourceBundleMode::LegacySeed && is_legacy_compatible_mode);
    record.kind == SourceRecordKind::BootstrapArchive
        && is_mode_match
        && record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_PROVIDER_ARCHIVE)
}

fn imported_source_record_satisfies_fetcher_input<'a>(
    expected: &SourceRecord,
    available_sources: &'a [SourceRecord],
    pinned_sources: &[SourceRecord],
) -> Result<&'a SourceRecord, SourceFetchBlocker> {
    if adapter_declares_unsupported(expected) {
        return Err(SourceFetchBlocker::UnsupportedSourceAdapter);
    }
    if adapter_declares_untrusted(expected) {
        return Err(SourceFetchBlocker::UntrustedSourceAdapter);
    }
    let stored_record = find_matching_source_record(expected, available_sources);
    if source_record_requires_network(expected, stored_record) {
        return Err(SourceFetchBlocker::NetworkRequiredSource);
    }
    let Some(stored_record) = stored_record else {
        return Err(SourceFetchBlocker::MissingSourceState);
    };
    if source_record_is_stale_for_preflight(expected, stored_record) {
        return Err(SourceFetchBlocker::StaleSourceState);
    }
    if !source_record_is_pinned(expected, stored_record, pinned_sources) {
        return Err(SourceFetchBlocker::UnpinnedSourceState);
    }
    if stored_record.files.is_empty() {
        return Err(SourceFetchBlocker::MissingMaterializedPayload);
    }
    assert!(source_record_is_pinned(expected, stored_record, pinned_sources));
    assert!(!stored_record.files.is_empty());
    Ok(stored_record)
}

fn source_fetch_override_for_record(
    record: &SourceRecord,
    source_state_blake3: &str,
) -> Result<(crunch_build::FetchSourceOverride, tempfile::TempDir), RunError> {
    validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    assert!(!record.identity.is_empty());
    assert!(record.files.len() <= MAX_SOURCE_FILES_PER_RECORD);
    let kind = source_fetch_override_kind(record)?;
    let url = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing url metadata", record.identity)))?
        .clone();
    let rev = if kind == crunch_build::FetchSourceOverrideKind::Git {
        Some(
            record
                .metadata
                .get(FETCH_ENV_REV_KEY)
                .ok_or_else(|| {
                    RunError::Internal(format!("VCS source record {} is missing revision", record.identity))
                })?
                .clone(),
        )
    } else {
        None
    };
    let scratch_dir = tempfile::Builder::new()
        .prefix("mantle-source-fetch-")
        .tempdir()
        .map_err(|err| RunError::Internal(format!("creating source fetch scratch dir: {err}")))?;
    let payload_path = scratch_dir.path().join("payload");
    materialize_source_record_for_fetch_override(record, kind, &payload_path)?;
    Ok((
        crunch_build::FetchSourceOverride {
            url,
            kind,
            rev,
            payload_path,
            source_state_blake3: source_state_blake3.to_string(),
        },
        scratch_dir,
    ))
}

fn source_fetch_override_kind(record: &SourceRecord) -> Result<crunch_build::FetchSourceOverrideKind, RunError> {
    match record.kind {
        SourceRecordKind::VcsSnapshot => Ok(crunch_build::FetchSourceOverrideKind::Git),
        SourceRecordKind::FixedUrl => {
            if record.metadata.get(FETCH_ENV_UNPACK_KEY).map(String::as_str) == Some("1") {
                return Ok(crunch_build::FetchSourceOverrideKind::Tarball);
            }
            if record.metadata.get(FETCH_ENV_EXECUTABLE_KEY).map(String::as_str) == Some("1") {
                return Ok(crunch_build::FetchSourceOverrideKind::Executable);
            }
            Ok(crunch_build::FetchSourceOverrideKind::File)
        }
        SourceRecordKind::BootstrapArchive if source_record_is_legacy_provider_fetch(record) => {
            if record.metadata.get(FETCH_ENV_UNPACK_KEY).map(String::as_str) != Some("1") {
                return Err(RunError::Internal(format!(
                    "legacy provider source record {} is not an unpacked fetch",
                    record.identity
                )));
            }
            Ok(crunch_build::FetchSourceOverrideKind::Tarball)
        }
        SourceRecordKind::LocalPath
        | SourceRecordKind::PackageMirror
        | SourceRecordKind::BootstrapArchive
        | SourceRecordKind::ProviderManifest
        | SourceRecordKind::ToolchainSourceRoot
        | SourceRecordKind::ProofInput => {
            Err(RunError::Internal(format!("source record {} is not a fixed fetcher input", record.identity)))
        }
    }
}

pub(crate) fn materialize_source_record_for_offline_use(record: &SourceRecord, target: &Path) -> Result<(), RunError> {
    let kind = source_fetch_override_kind(record)?;
    materialize_source_record_for_fetch_override(record, kind, target)?;
    let expected_hash = expected_source_record_hash(record)?;
    verify_captured_source_record(record, target, &expected_hash)?;
    assert!(target.exists());
    assert!(!record.files.is_empty());
    Ok(())
}

fn materialize_source_record_for_fetch_override(
    record: &SourceRecord,
    kind: crunch_build::FetchSourceOverrideKind,
    payload_path: &Path,
) -> Result<(), RunError> {
    match kind {
        crunch_build::FetchSourceOverrideKind::File | crunch_build::FetchSourceOverrideKind::Executable => {
            materialize_flat_fetch_record_payload(record, payload_path)
        }
        crunch_build::FetchSourceOverrideKind::Tarball if source_record_uses_tarball_archive_payload(record) => {
            materialize_tarball_archive_fetch_record(record, payload_path)
        }
        crunch_build::FetchSourceOverrideKind::Tarball | crunch_build::FetchSourceOverrideKind::Git => {
            materialize_source_record_payload(record, payload_path)
        }
    }
}

fn materialize_tarball_archive_fetch_record(record: &SourceRecord, payload_path: &Path) -> Result<(), RunError> {
    validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    let url = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing URL", record.identity)))?;
    let archive_path = payload_path.with_extension("source-archive");
    materialize_flat_fetch_record_payload(record, &archive_path)?;
    let payload_text = payload_path
        .to_str()
        .ok_or_else(|| RunError::Internal("offline tarball output path is not UTF-8".to_string()))?;
    crunch_build::fetcher::unpack_archive_file(url, &archive_path, payload_text)
        .map_err(|error| RunError::Internal(format!("unpacking offline source archive {}: {error}", record.identity)))
}

fn materialize_flat_fetch_record_payload(record: &SourceRecord, payload_path: &Path) -> Result<(), RunError> {
    validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    if record.files.is_empty() {
        return Err(RunError::Internal(format!("flat source record {} has no file payload", record.identity)));
    }
    let path = record.files[0].path.as_str();
    if record.files.iter().any(|file| file.path != path || file.file_type != SourceFileType::Regular) {
        return Err(RunError::Internal(format!(
            "flat source record {} must contain exactly one logical regular file payload",
            record.identity
        )));
    }
    if record.files[0].chunk_index.is_some() {
        return materialize_chunked_regular_file_entries_at_path(&record.files, payload_path);
    }
    if record.files.len() != 1 {
        return Err(RunError::Internal(format!(
            "flat source record {} must contain exactly one file payload",
            record.identity
        )));
    }
    materialize_regular_file_entry(&record.files[0], payload_path)
}

fn materialize_chunked_regular_file_entries_at_path(
    files: &[SourceFileEntry],
    output_path: &Path,
) -> Result<(), RunError> {
    assert!(files.len() >= usize::try_from(MIN_SOURCE_FILE_CHUNK_COUNT).expect("chunk count fits in usize"));
    let mut output = fs::File::create(output_path)
        .map_err(|err| RunError::Internal(format!("creating chunked source file {}: {err}", output_path.display())))?;
    for file in files {
        let content = decode_regular_file_content(file)?;
        output.write_all(&content).map_err(|err| {
            RunError::Internal(format!("writing chunked source file {}: {err}", output_path.display()))
        })?;
    }
    output
        .flush()
        .map_err(|err| RunError::Internal(format!("flushing chunked source file {}: {err}", output_path.display())))?;
    set_materialized_file_permissions(output_path, files[0].executable)
}

fn materialize_export_records(
    records: &[SourceRecord],
    imported_records: &[SourceRecord],
) -> Result<Vec<SourceRecord>, RunError> {
    let mut materialized = Vec::with_capacity(records.len());
    for record in records {
        let captured = if source_record_is_legacy_provider_fetch(record) {
            materialize_fetcher_record(record, imported_records, false)?
        } else {
            match record.kind {
                SourceRecordKind::FixedUrl => materialize_fetcher_record(record, imported_records, false)?,
                SourceRecordKind::VcsSnapshot => materialize_fetcher_record(record, imported_records, true)?,
                _ => record.clone(),
            }
        };
        materialized.push(captured);
    }
    Ok(materialized)
}

fn materialize_export_records_with_connected_fetch(
    records: &[SourceRecord],
    imported_records: &[SourceRecord],
    fetch_calls: &mut u32,
) -> Result<Vec<SourceRecord>, RunError> {
    let mut materialized = Vec::with_capacity(records.len());
    let mut reusable_records = imported_records.to_vec();
    for record in records {
        let captured = if source_record_is_fetcher_input(record) {
            if let Some(stored) = find_matching_materialized_source_record(record, &reusable_records) {
                verify_imported_record_fixed_output(record, stored)?;
                stored.clone()
            } else {
                *fetch_calls = fetch_calls
                    .checked_add(1)
                    .ok_or_else(|| RunError::Internal("connected source fetch count overflow".to_string()))?;
                let fetched = fetch_and_materialize_source_record(record)?;
                reusable_records.push(fetched.clone());
                fetched
            }
        } else {
            record.clone()
        };
        materialized.push(captured);
    }
    Ok(materialized)
}

fn verify_imported_record_fixed_output(expected: &SourceRecord, stored: &SourceRecord) -> Result<(), RunError> {
    let expected_hash = expected_source_record_hash(expected)?;
    let kind = source_fetch_override_kind(stored)?;
    let scratch = tempfile::Builder::new()
        .prefix("mantle-source-imported-verify-")
        .tempdir()
        .map_err(|error| RunError::Internal(format!("creating imported source verification scratch: {error}")))?;
    let output = scratch.path().join("output");
    materialize_source_record_for_fetch_override(stored, kind, &output)?;
    verify_captured_source_record(expected, &output, &expected_hash)
}

fn fetch_and_materialize_source_record(record: &SourceRecord) -> Result<SourceRecord, RunError> {
    let expected_hash = expected_source_record_hash(record)?;
    let scratch = tempfile::Builder::new()
        .prefix("mantle-source-connected-fetch-")
        .tempdir()
        .map_err(|error| RunError::Internal(format!("creating connected source fetch scratch: {error}")))?;
    if source_record_uses_tarball_archive_payload(record) {
        return capture_tarball_archive_source_record(record, &expected_hash, scratch.path());
    }
    let fetch = fetch_from_source_record(record, &expected_hash)?;
    let output = scratch.path().join("output");
    let output_text = output
        .to_str()
        .ok_or_else(|| RunError::Internal("connected source fetch path is not UTF-8".to_string()))?;
    crunch_build::fetcher::fetch_to_store(&fetch, output_text)
        .map_err(|error| RunError::Internal(format!("capturing source record {}: {error}", record.identity)))?;
    verify_captured_source_record(record, &output, &expected_hash)?;
    materialize_source_record_from_path(record, &output, record.kind == SourceRecordKind::VcsSnapshot)
}

fn capture_tarball_archive_source_record(
    record: &SourceRecord,
    expected_hash: &NixHash,
    scratch: &Path,
) -> Result<SourceRecord, RunError> {
    let url = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing URL", record.identity)))?;
    let archive = scratch.join("archive");
    let output = scratch.join("output");
    let archive_text = archive
        .to_str()
        .ok_or_else(|| RunError::Internal("connected source archive path is not UTF-8".to_string()))?;
    let output_text = output
        .to_str()
        .ok_or_else(|| RunError::Internal("connected source output path is not UTF-8".to_string()))?;
    crunch_build::fetcher::fetch_raw_to_file(url, archive_text)
        .map_err(|error| RunError::Internal(format!("capturing source archive {}: {error}", record.identity)))?;
    crunch_build::fetcher::unpack_archive_file(url, &archive, output_text).map_err(|error| {
        RunError::Internal(format!("unpacking captured source archive {}: {error}", record.identity))
    })?;
    verify_captured_source_record(record, &output, expected_hash)?;
    materialize_source_record_from_path(record, &archive, false)
}

fn expected_source_record_hash(record: &SourceRecord) -> Result<NixHash, RunError> {
    let algo_text = record
        .metadata
        .get(RECORD_METADATA_HASH_ALGO_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing hash algorithm", record.identity)))?;
    let algo = HashAlgo::try_from(algo_text.as_str()).map_err(|error| {
        RunError::Internal(format!("source record {} has invalid hash algorithm: {error}", record.identity))
    })?;
    let hash_text = record
        .metadata
        .get(RECORD_METADATA_HASH_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing expected hash", record.identity)))?;
    if hash_text.contains('-') {
        return NixHash::from_sri(hash_text).map_err(|error| {
            RunError::Internal(format!("source record {} has invalid SRI hash: {error}", record.identity))
        });
    }
    let digest = HEXLOWER.decode(hash_text.as_bytes()).map_err(|error| {
        RunError::Internal(format!("source record {} has invalid hex hash: {error}", record.identity))
    })?;
    NixHash::from_algo_and_digest(algo, &digest).map_err(|error| {
        RunError::Internal(format!("source record {} has invalid hash digest: {error}", record.identity))
    })
}

fn fetch_from_source_record(record: &SourceRecord, expected_hash: &NixHash) -> Result<crunch_build::Fetch, RunError> {
    let url_text = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing URL", record.identity)))?;
    if record.kind == SourceRecordKind::VcsSnapshot {
        let rev = record
            .metadata
            .get(FETCH_ENV_REV_KEY)
            .ok_or_else(|| RunError::Internal(format!("source record {} is missing Git revision", record.identity)))?;
        return Ok(crunch_build::Fetch::Git {
            url: url_text.clone(),
            rev: rev.clone(),
            exp_hash: Some(expected_hash.clone()),
        });
    }
    let url = Url::parse(url_text)
        .map_err(|error| RunError::Internal(format!("source record {} has invalid URL: {error}", record.identity)))?;
    if record.metadata.get(FETCH_ENV_UNPACK_KEY).map(String::as_str) == Some("1") {
        return Ok(crunch_build::Fetch::Tarball {
            url,
            exp_nar_sha256: None,
        });
    }
    if record.metadata.get(FETCH_ENV_EXECUTABLE_KEY).map(String::as_str) == Some("1") {
        return Ok(crunch_build::Fetch::Nar {
            url,
            hash: expected_hash.clone(),
            executable: true,
        });
    }
    Ok(crunch_build::Fetch::Url {
        url,
        exp_hash: Some(expected_hash.clone()),
    })
}

fn verify_captured_source_record(
    record: &SourceRecord,
    output: &Path,
    expected_hash: &NixHash,
) -> Result<(), RunError> {
    let mode = record
        .metadata
        .get(RECORD_METADATA_HASH_MODE_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing hash mode", record.identity)))?;
    let verification = match mode.as_str() {
        "flat" => crunch_build::fetcher::verify_flat_hash(
            output
                .to_str()
                .ok_or_else(|| RunError::Internal("connected source output path is not UTF-8".to_string()))?,
            expected_hash,
            &record.identity,
        ),
        "recursive" => crunch_build::fetcher::verify_recursive_hash(output, expected_hash, &record.identity),
        other => {
            return Err(RunError::Internal(format!(
                "source record {} has unsupported hash mode {other}",
                record.identity
            )));
        }
    };
    verification
        .map_err(|error| RunError::Internal(format!("validating captured source record {}: {error}", record.identity)))
}

fn materialize_fetcher_record(
    record: &SourceRecord,
    available_sources: &[SourceRecord],
    is_skipping_git_dir: bool,
) -> Result<SourceRecord, RunError> {
    if let Some(stored_record) = find_matching_materialized_source_record(record, available_sources) {
        return Ok(stored_record.clone());
    }
    materialize_file_url_record(record, is_skipping_git_dir)
}

fn find_matching_materialized_source_record<'a>(
    expected: &SourceRecord,
    records: &'a [SourceRecord],
) -> Option<&'a SourceRecord> {
    records
        .iter()
        .find(|stored| source_record_metadata_matches_preflight(expected, stored) && !stored.files.is_empty())
}

fn materialize_file_url_record(record: &SourceRecord, is_skipping_git_dir: bool) -> Result<SourceRecord, RunError> {
    let url_text = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing url metadata", record.identity)))?;
    let payload_path = local_file_url_path(url_text).ok_or_else(|| {
        RunError::Internal(format!(
            "source bundle export cannot materialize non-local source URL for {}: {url_text}",
            record.identity
        ))
    })?;
    if record.kind == SourceRecordKind::VcsSnapshot {
        verify_local_vcs_snapshot_revision(record, &payload_path)?;
    }
    materialize_source_record_from_path(record, &payload_path, is_skipping_git_dir)
}

fn verify_local_vcs_snapshot_revision(record: &SourceRecord, checkout_path: &Path) -> Result<(), RunError> {
    let requested_rev = record.metadata.get(FETCH_ENV_REV_KEY).ok_or_else(|| {
        RunError::Internal(format!("VCS source record {} is missing revision metadata", record.identity))
    })?;
    let git_dir = local_checkout_git_dir(checkout_path)?;
    let head_revision = resolve_git_revision(&git_dir, GIT_HEAD_REF)?;
    let requested_revision = resolve_git_revision(&git_dir, requested_rev)?;
    if head_revision != requested_revision {
        return Err(RunError::Internal(format!(
            "VCS source record {} checkout revision mismatch: {head_revision} != {requested_revision}",
            record.identity
        )));
    }
    Ok(())
}

fn local_checkout_git_dir(checkout_path: &Path) -> Result<PathBuf, RunError> {
    let dot_git = checkout_path.join(DOT_GIT_DIR_NAME);
    assert!(dot_git.starts_with(checkout_path));
    assert!(dot_git.ends_with(DOT_GIT_DIR_NAME));
    let metadata = fs::symlink_metadata(&dot_git)
        .map_err(|err| RunError::Internal(format!("reading local VCS metadata {}: {err}", dot_git.display())))?;
    if metadata.is_dir() {
        return Ok(dot_git);
    }
    if metadata.is_file() {
        let pointer = fs::read_to_string(&dot_git).map_err(|err| {
            RunError::Internal(format!("reading local VCS gitdir pointer {}: {err}", dot_git.display()))
        })?;
        let target = pointer.trim().strip_prefix(GIT_DIR_POINTER_PREFIX).ok_or_else(|| {
            RunError::Internal(format!("local VCS metadata {} is not a gitdir pointer", dot_git.display()))
        })?;
        if target.is_empty() || target.contains('\0') {
            return Err(RunError::Internal(format!("unsafe local VCS gitdir pointer in {}", dot_git.display())));
        }
        let target_path = PathBuf::from(target.trim());
        if target_path.is_absolute() {
            return Ok(target_path);
        }
        return Ok(checkout_path.join(target_path));
    }
    Err(RunError::Internal(format!("local VCS metadata {} is not a file or dir", dot_git.display())))
}

fn resolve_git_revision(git_dir: &Path, revision: &str) -> Result<String, RunError> {
    validate_git_revision_text(revision)?;
    assert!(!revision.is_empty());
    assert!(!revision.contains('\0'));
    let mut current_revision = revision.to_string();
    for _ in 0..MAX_GIT_REF_INDIRECTIONS {
        validate_git_revision_text(&current_revision)?;
        if is_git_object_id(&current_revision) {
            return Ok(current_revision);
        }
        let ref_text = read_git_ref_text(git_dir, &current_revision)?;
        if let Some(target_ref) = ref_text.strip_prefix(GIT_REF_PREFIX) {
            current_revision = target_ref.trim().to_string();
            continue;
        }
        if is_git_object_id(&ref_text) {
            return Ok(ref_text);
        }
        return Err(RunError::Internal(format!("local VCS ref {current_revision} does not resolve to an object id")));
    }
    Err(RunError::Internal(format!(
        "local VCS ref {revision} exceeds {MAX_GIT_REF_INDIRECTIONS} symbolic indirections"
    )))
}

fn read_git_ref_text(git_dir: &Path, rev: &str) -> Result<String, RunError> {
    let ref_path = git_dir.join(rev);
    match fs::read_to_string(&ref_path) {
        Ok(text) => return Ok(text.trim().to_string()),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(RunError::Internal(format!("reading local VCS ref {}: {err}", ref_path.display())));
        }
    }
    read_git_packed_ref(git_dir, rev)
}

fn read_git_packed_ref(git_dir: &Path, rev: &str) -> Result<String, RunError> {
    let packed_refs_path = git_dir.join(GIT_PACKED_REFS_FILE);
    let text = fs::read_to_string(&packed_refs_path).map_err(|err| {
        RunError::Internal(format!("reading local VCS packed refs {} for {rev}: {err}", packed_refs_path.display()))
    })?;
    for line in text.lines() {
        if git_packed_ref_line_matches(GitPackedRefMatch { line, revision: rev }) {
            let object_id = line
                .split_whitespace()
                .next()
                .ok_or_else(|| RunError::Internal(format!("local VCS packed ref {rev} is malformed")))?;
            validate_git_object_id(object_id)?;
            return Ok(object_id.to_string());
        }
    }
    Err(RunError::Internal(format!("local VCS ref {rev} was not found")))
}

fn git_packed_ref_line_matches(request: GitPackedRefMatch<'_>) -> bool {
    if request.line.is_empty() {
        return false;
    }
    if request.line.starts_with(PACKED_REF_COMMENT_PREFIX) {
        return false;
    }
    if request.line.starts_with(PACKED_REF_PEELED_PREFIX) {
        return false;
    }
    request.line.split_whitespace().nth(1) == Some(request.revision)
}

fn validate_git_revision_text(revision: &str) -> Result<(), RunError> {
    if revision.is_empty() {
        return Err(RunError::Internal(format!("unsafe local VCS revision '{revision}'")));
    }
    if revision.contains('\0') {
        return Err(RunError::Internal(format!("unsafe local VCS revision '{revision}'")));
    }
    if revision.contains("..") {
        return Err(RunError::Internal(format!("unsafe local VCS revision '{revision}'")));
    }
    if revision.contains('\\') {
        return Err(RunError::Internal(format!("unsafe local VCS revision '{revision}'")));
    }
    if revision.starts_with('/') {
        return Err(RunError::Internal(format!("unsafe local VCS revision '{revision}'")));
    }
    assert!(!revision.is_empty());
    assert!(!revision.starts_with('/'));
    if revision == GIT_HEAD_REF || revision.starts_with(GIT_REFS_PREFIX) || is_git_object_id(revision) {
        return Ok(());
    }
    Err(RunError::Internal(format!("local VCS revision '{revision}' must be an object id or refs/* name")))
}

fn is_git_object_id(value: &str) -> bool {
    value.len() == GIT_OBJECT_ID_HEX_BYTES && HEXLOWER.decode(value.as_bytes()).is_ok()
}

fn validate_git_object_id(value: &str) -> Result<(), RunError> {
    if is_git_object_id(value) {
        return Ok(());
    }
    Err(RunError::Internal(format!(
        "local VCS object id must be {GIT_OBJECT_ID_HEX_BYTES} lowercase hex bytes"
    )))
}

pub(crate) fn materialize_source_record_from_path(
    record: &SourceRecord,
    payload_path: &Path,
    is_skipping_git_dir: bool,
) -> Result<SourceRecord, RunError> {
    let (files, payload_bytes) = if source_record_is_fetcher_input(record) {
        canonicalize_fetch_payload_entries(payload_path, is_skipping_git_dir)?
    } else {
        canonicalize_payload_entries_with_policy(
            payload_path,
            is_skipping_git_dir,
            source_record_uses_canonical_chunks(record),
            None,
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                == Some(BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE)
                && record.metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).is_some_and(|mode| {
                    BootstrapSourceBundleMode::parse(mode).is_ok_and(BootstrapSourceBundleMode::is_lock_vendor)
                }),
        )?
    };
    let content_blake3 = digest_source_record_content(&record.kind, &record.metadata, &files)?;
    Ok(SourceRecord {
        payload_bytes,
        content_blake3,
        files,
        ..record.clone()
    })
}

pub(crate) fn materialize_imported_source_record_for_store_path(
    state_dir: &Path,
    store_prefix: &str,
    logical_store_path: impl AsRef<str>,
    target: &Path,
) -> Result<bool, RunError> {
    let lookup = StorePathLookup {
        store_prefix,
        logical_store_path: logical_store_path.as_ref(),
    };
    let available_sources = read_imported_source_records(state_dir)?;
    for record in &available_sources {
        if imported_record_matches_store_path(record, &lookup) {
            materialize_source_record_payload(record, target)?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn imported_record_matches_store_path(record: &SourceRecord, lookup: &StorePathLookup<'_>) -> bool {
    if record.files.is_empty() {
        return false;
    }
    if record.store_prefix.as_deref() != Some(lookup.store_prefix) {
        return false;
    }
    record.metadata.get(RECORD_METADATA_STORE_PATH_KEY).map(String::as_str) == Some(lookup.logical_store_path)
}

pub(crate) fn materialize_source_record_exact_payload(record: &SourceRecord, target: &Path) -> Result<(), RunError> {
    validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    if record.files.is_empty() {
        return Err(RunError::Internal(format!("source record {} has no materialized payload", record.identity)));
    }
    let is_flat_payload = record.metadata.get(FOREIGN_PAYLOAD_SHAPE_METADATA_KEY).map(String::as_str)
        == Some(FOREIGN_PAYLOAD_SHAPE_FLAT_FILE);
    if !is_flat_payload {
        return materialize_source_record_payload(record, target);
    }
    if record.files.iter().any(|file| file.file_type == SourceFileType::Symlink) {
        return Err(RunError::Internal(format!("source record {} has an unsupported root symlink", record.identity)));
    }
    if source_record_uses_canonical_chunks(record) {
        materialize_chunked_regular_file_entries_at_path(&record.files, target)?;
    } else {
        assert_eq!(record.files.len(), 1);
        materialize_regular_file_entry(&record.files[0], target)?;
    }
    let mut observed = materialize_source_record_from_path(record, target, false)?;
    if observed.files.len() == record.files.len() {
        for (observed_file, expected_file) in observed.files.iter_mut().zip(&record.files) {
            observed_file.path.clone_from(&expected_file.path);
        }
        observed.content_blake3 = digest_source_record_content(&observed.kind, &observed.metadata, &observed.files)?;
    }
    if observed.files != record.files || observed.content_blake3 != record.content_blake3 {
        return Err(RunError::Internal(format!(
            "materialized source record {} does not preserve declared files and identity",
            record.identity
        )));
    }
    assert_eq!(observed.payload_bytes, record.payload_bytes);
    Ok(())
}

pub(crate) fn materialize_source_record_payload(record: &SourceRecord, target: &Path) -> Result<(), RunError> {
    materialize_source_record_payload_shared(record, target, None).map(|_| ())
}

pub(crate) fn materialize_source_record_payload_shared(
    record: &SourceRecord,
    target: &Path,
    shared_cache_root: Option<&Path>,
) -> Result<SharedStoreWriteStats, RunError> {
    validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    if record.files.is_empty() {
        return Err(RunError::Internal(format!("source record {} has no materialized payload", record.identity)));
    }
    let stats = match shared_cache_root {
        Some(cache_root) => materialize_from_shared_tree(record, target, cache_root)?,
        None => {
            fs::create_dir_all(target).map_err(|err| {
                RunError::Internal(format!("creating materialized source root {}: {err}", target.display()))
            })?;
            materialize_source_record_files(record, target)?;
            SharedStoreWriteStats {
                bytes_written: record.payload_bytes,
                bytes_shared: 0,
            }
        }
    };
    let observed = materialize_source_record_from_path(record, target, false)?;
    if observed.files != record.files || observed.content_blake3 != record.content_blake3 {
        return Err(RunError::Internal(format!(
            "materialized source record {} does not preserve declared files and identity",
            record.identity
        )));
    }
    assert_eq!(observed.payload_bytes, record.payload_bytes);
    assert_eq!(observed.files.len(), record.files.len());
    Ok(stats)
}

fn materialize_from_shared_tree(
    record: &SourceRecord,
    target: &Path,
    cache_root: &Path,
) -> Result<SharedStoreWriteStats, RunError> {
    let trees_dir = cache_root.join(SHARED_TREES_DIR_NAME);
    fs::create_dir_all(&trees_dir).map_err(|err| {
        RunError::Internal(format!("creating shared source trees dir {}: {err}", trees_dir.display()))
    })?;
    let cached_root = trees_dir.join(&record.content_blake3);
    let mut stats = SharedStoreWriteStats::default();
    if cached_root.exists() {
        verify_materialized_tree_matches_record(record, &cached_root, "cached shared source tree")?;
        stats.bytes_shared = record.payload_bytes;
    } else {
        populate_shared_source_tree(record, &trees_dir, &cached_root)?;
        stats.bytes_written = record.payload_bytes;
    }
    fs::create_dir_all(target)
        .map_err(|err| RunError::Internal(format!("creating materialized source root {}: {err}", target.display())))?;
    link_or_copy_materialized_tree(record, &cached_root, target)?;
    Ok(stats)
}

fn populate_shared_source_tree(record: &SourceRecord, trees_dir: &Path, cached_root: &Path) -> Result<(), RunError> {
    let tmp_root = trees_dir.join(format!(".tmp-{}-{}", record.content_blake3, std::process::id()));
    if tmp_root.exists() {
        fs::remove_dir_all(&tmp_root).map_err(|err| {
            RunError::Internal(format!("cleaning stale shared tree temp {}: {err}", tmp_root.display()))
        })?;
    }
    fs::create_dir_all(&tmp_root)
        .map_err(|err| RunError::Internal(format!("creating shared tree temp {}: {err}", tmp_root.display())))?;
    materialize_source_record_files(record, &tmp_root)?;
    verify_materialized_tree_matches_record(record, &tmp_root, "staged shared source tree")?;
    if let Err(rename_err) = fs::rename(&tmp_root, cached_root) {
        let _ = fs::remove_dir_all(&tmp_root);
        if cached_root.exists() {
            return verify_materialized_tree_matches_record(record, cached_root, "cached shared source tree");
        }
        return Err(RunError::Internal(format!(
            "publishing shared source tree {}: {rename_err}",
            cached_root.display()
        )));
    }
    Ok(())
}

fn verify_materialized_tree_matches_record(record: &SourceRecord, root: &Path, label: &str) -> Result<(), RunError> {
    let observed = materialize_source_record_from_path(record, root, false)?;
    if observed.files != record.files || observed.content_blake3 != record.content_blake3 {
        return Err(RunError::Internal(format!(
            "{label} {} at {} failed integrity verification",
            record.identity,
            root.display()
        )));
    }
    Ok(())
}

fn next_source_file_group_end(files: &[SourceFileEntry], start: usize) -> usize {
    let path = files[start].path.as_str();
    let mut end = start + 1;
    while end < files.len() && files[end].path == path {
        end += 1;
    }
    end
}

fn link_or_copy_materialized_tree(
    record: &SourceRecord,
    source_root: &Path,
    target_root: &Path,
) -> Result<(), RunError> {
    let mut group_start = 0usize;
    while group_start < record.files.len() {
        let group_end = next_source_file_group_end(&record.files, group_start);
        let entry = &record.files[group_start];
        let src = source_root.join(&entry.path);
        let dst = prepare_source_output_path(entry, target_root)?;
        match entry.file_type {
            SourceFileType::Regular => {
                if dst.exists() {
                    fs::remove_file(&dst).map_err(|err| {
                        RunError::Internal(format!("removing existing source payload {}: {err}", dst.display()))
                    })?;
                }
                if fs::hard_link(&src, &dst).is_err() {
                    fs::copy(&src, &dst).map_err(|err| {
                        RunError::Internal(format!(
                            "copying shared source file {} to {}: {err}",
                            src.display(),
                            dst.display()
                        ))
                    })?;
                    set_materialized_file_permissions(&dst, entry.executable)?;
                }
            }
            SourceFileType::Symlink => materialize_symlink_file_entry(entry, &dst)?,
        }
        group_start = group_end;
    }
    Ok(())
}

fn source_record_uses_canonical_chunks(record: &SourceRecord) -> bool {
    record.files.iter().any(|file| file.chunk_index.is_some())
}

fn materialize_source_record_files(record: &SourceRecord, target: &Path) -> Result<(), RunError> {
    let mut group_start = 0usize;
    while group_start < record.files.len() {
        let group_end = next_source_file_group_end(&record.files, group_start);
        let files = &record.files[group_start..group_end];
        if files[0].chunk_index.is_some() {
            materialize_chunked_regular_file_entries(files, target)?;
        } else {
            materialize_source_file_entry(&files[0], target)?;
        }
        group_start = group_end;
    }
    Ok(())
}

fn prepare_source_output_path(file: &SourceFileEntry, target: &Path) -> Result<PathBuf, RunError> {
    let output_path = target.join(&file.path);
    if !output_path.starts_with(target) {
        return Err(RunError::Internal(format!("source file {} escapes materialization root", file.path)));
    }
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("creating source payload dir {}: {err}", parent.display())))?;
    }
    Ok(output_path)
}

fn materialize_source_file_entry(file: &SourceFileEntry, target: &Path) -> Result<(), RunError> {
    validate_source_file_entry(file, ManifestPayloadValidation::VerifyPayloads)?;
    if file.chunk_index.is_some() {
        return Err(RunError::Internal(format!("source file chunk {} requires grouped materialization", file.path)));
    }
    let output_path = prepare_source_output_path(file, target)?;
    match file.file_type {
        SourceFileType::Regular => materialize_regular_file_entry(file, &output_path),
        SourceFileType::Symlink => materialize_symlink_file_entry(file, &output_path),
    }
}

fn materialize_chunked_regular_file_entries(files: &[SourceFileEntry], target: &Path) -> Result<(), RunError> {
    assert!(files.len() >= usize::try_from(MIN_SOURCE_FILE_CHUNK_COUNT).expect("chunk count fits in usize"));
    assert!(files.iter().all(|file| file.path == files[0].path));
    let output_path = prepare_source_output_path(&files[0], target)?;
    materialize_chunked_regular_file_entries_at_path(files, &output_path)
}

fn materialize_regular_file_entry(file: &SourceFileEntry, output_path: &Path) -> Result<(), RunError> {
    let content = decode_regular_file_content(file)?;
    fs::write(output_path, content)
        .map_err(|err| RunError::Internal(format!("writing source payload file {}: {err}", output_path.display())))?;
    set_materialized_file_permissions(output_path, file.executable)
}

#[cfg(unix)]
fn set_materialized_file_permissions(output_path: &Path, executable: bool) -> Result<(), RunError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable {
        UNIX_EXECUTABLE_FILE_MODE
    } else {
        UNIX_REGULAR_FILE_MODE
    };
    let permissions = fs::Permissions::from_mode(mode);
    fs::set_permissions(output_path, permissions)
        .map_err(|err| RunError::Internal(format!("setting source payload file mode {}: {err}", output_path.display())))
}

#[cfg(not(unix))]
fn set_materialized_file_permissions(_output_path: &Path, _executable: bool) -> Result<(), RunError> {
    Ok(())
}

#[cfg(unix)]
fn materialize_symlink_file_entry(file: &SourceFileEntry, output_path: &Path) -> Result<(), RunError> {
    use std::os::unix::fs::symlink;
    let target = file
        .symlink_target
        .as_ref()
        .ok_or_else(|| RunError::Internal(format!("symlink source file {} is missing target", file.path)))?;
    symlink(target, output_path)
        .map_err(|err| RunError::Internal(format!("creating source payload symlink {}: {err}", output_path.display())))
}

#[cfg(not(unix))]
fn materialize_symlink_file_entry(file: &SourceFileEntry, _output_path: &Path) -> Result<(), RunError> {
    Err(RunError::Internal(format!(
        "symlink source file {} cannot be materialized on this platform",
        file.path
    )))
}

fn local_file_url_path(raw_url: &str) -> Option<PathBuf> {
    let parsed = Url::parse(raw_url).ok()?;
    if parsed.scheme() != FILE_URL_SCHEME {
        return None;
    }
    parsed.to_file_path().ok()
}

#[cfg(test)]
fn walk_derivation_source_records(
    pending: &mut Vec<DerivationSourceWalkItem<'_>>,
    store_prefix: &str,
    records: &mut Vec<SourceRecord>,
) -> Result<(), RunError> {
    assert!(pending.len() <= MAX_DERIVED_SOURCE_WALK_ITEMS);
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    let mut visited_nodes_len = 0usize;
    for _ in 0..MAX_DERIVED_SOURCE_WALK_ITEMS {
        let Some(item) = pending.pop() else { return Ok(()) };
        match item {
            DerivationSourceWalkItem::Derivation(derivation) => {
                visited_nodes_len = visited_nodes_len
                    .checked_add(1)
                    .ok_or_else(|| RunError::Internal("derived source walk count overflow".to_string()))?;
                if visited_nodes_len > MAX_DERIVED_SOURCE_WALK_NODES {
                    return Err(RunError::Internal(format!(
                        "derived source walk exceeds {MAX_DERIVED_SOURCE_WALK_NODES} derivation nodes"
                    )));
                }
                if let Some(record) = fixed_fetcher_source_record(derivation)? {
                    push_bounded_source_record(records, record)?;
                }
                queue_derivation_inputs(derivation, pending)?;
            }
            DerivationSourceWalkItem::StorePath(source_path) => {
                let record = store_path_source_record(StorePathSourceRequest {
                    source_path,
                    store_prefix,
                })?;
                push_bounded_source_record(records, record)?;
            }
        }
    }
    Err(RunError::Internal(format!(
        "derived source walk exceeds {MAX_DERIVED_SOURCE_WALK_ITEMS} total items"
    )))
}

#[cfg(test)]
fn queue_derivation_inputs<'a>(
    derivation: &'a crunch_glue::CrunchDerivation,
    pending: &mut Vec<DerivationSourceWalkItem<'a>>,
) -> Result<(), RunError> {
    let next_len = pending
        .len()
        .checked_add(derivation.inputs.len())
        .ok_or_else(|| RunError::Internal("derived source walk queue overflow".to_string()))?;
    if next_len > MAX_DERIVED_SOURCE_WALK_ITEMS {
        return Err(RunError::Internal(format!(
            "derived source walk queue exceeds {MAX_DERIVED_SOURCE_WALK_ITEMS} items"
        )));
    }
    pending
        .try_reserve(derivation.inputs.len())
        .map_err(|err| RunError::Internal(format!("reserving derived source walk queue: {err}")))?;
    for input in derivation.inputs.iter().rev() {
        let item = match input {
            crunch_glue::Input::Source(source_path) => DerivationSourceWalkItem::StorePath(source_path),
            crunch_glue::Input::DerivationFile(reference) => {
                return Err(RunError::Internal(format!(
                    "derived source walk requires pipeline resolution for derivation-file input {}",
                    reference.path
                )));
            }
            crunch_glue::Input::ResolvedDerivation(reference) => {
                return Err(RunError::Internal(format!(
                    "derived source walk cannot recover source records from preconverted derivation {}",
                    reference.drv_path
                )));
            }
            crunch_glue::Input::OutputSelection(output) => DerivationSourceWalkItem::Derivation(&output.drv),
            crunch_glue::Input::PlanOutput(reference) => DerivationSourceWalkItem::Derivation(&reference.producer),
            crunch_glue::Input::Derivation(input_derivation) => DerivationSourceWalkItem::Derivation(input_derivation),
        };
        pending.push(item);
    }
    assert_eq!(pending.len(), next_len);
    assert!(pending.len() <= MAX_DERIVED_SOURCE_WALK_ITEMS);
    Ok(())
}

fn push_bounded_source_record(records: &mut Vec<SourceRecord>, record: SourceRecord) -> Result<(), RunError> {
    if records.len() >= MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("source record count exceeds {MAX_SOURCE_RECORDS}")));
    }
    records
        .try_reserve(1)
        .map_err(|err| RunError::Internal(format!("reserving derived source record: {err}")))?;
    records.push(record);
    Ok(())
}

fn fixed_fetcher_source_record(derivation: &crunch_glue::CrunchDerivation) -> Result<Option<SourceRecord>, RunError> {
    if derivation.builder != BUILTIN_FETCHURL_BUILDER {
        return Ok(None);
    }
    assert_eq!(derivation.builder, BUILTIN_FETCHURL_BUILDER);
    let fixed_output = derivation.fixed_output.as_ref().ok_or_else(|| {
        RunError::Internal(format!("builtin fetcher {} cannot be source-bundled without fixed_output", derivation.name))
    })?;
    let url = derivation
        .env
        .get(FETCH_ENV_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("builtin fetcher {} is missing env.url", derivation.name)))?;
    let mut metadata = BTreeMap::new();
    metadata.insert(RECORD_METADATA_BUILDER_KEY.to_string(), derivation.builder.clone());
    metadata.insert(RECORD_METADATA_HASH_ALGO_KEY.to_string(), fixed_output.algo.clone());
    metadata.insert(RECORD_METADATA_HASH_KEY.to_string(), fixed_output.hash.clone());
    metadata.insert(RECORD_METADATA_HASH_MODE_KEY.to_string(), fixed_output.mode.clone());
    metadata.insert(RECORD_METADATA_NAME_KEY.to_string(), derivation.name.clone());
    metadata.insert(RECORD_METADATA_URL_KEY.to_string(), url.clone());
    copy_optional_env_metadata(&derivation.env, &mut metadata, FETCH_ENV_EXECUTABLE_KEY);
    copy_optional_env_metadata(&derivation.env, &mut metadata, FETCH_ENV_FETCH_POLICY_KEY);
    copy_optional_env_metadata(&derivation.env, &mut metadata, FETCH_ENV_REV_KEY);
    copy_optional_env_metadata(&derivation.env, &mut metadata, FETCH_ENV_TYPE_KEY);
    copy_optional_env_metadata(&derivation.env, &mut metadata, FETCH_ENV_UNPACK_KEY);
    if metadata.get(FETCH_ENV_UNPACK_KEY).map(String::as_str) == Some("1") {
        metadata.insert(RECORD_METADATA_PAYLOAD_ENCODING_KEY.to_string(), TARBALL_ARCHIVE_PAYLOAD_ENCODING.to_string());
    }
    assert_eq!(metadata.get(RECORD_METADATA_URL_KEY), Some(url));
    let kind = if derivation.env.get(FETCH_ENV_TYPE_KEY).map(String::as_str) == Some(FETCH_ENV_TYPE_GIT) {
        SourceRecordKind::VcsSnapshot
    } else if metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str)
        == Some(crate::bootstrap_source_root::LEGACY_MUSL_CC_URL)
        && metadata.get(RECORD_METADATA_HASH_KEY).map(String::as_str)
            == Some(crate::bootstrap_source_root::LEGACY_MUSL_CC_HASH)
    {
        SourceRecordKind::BootstrapArchive
    } else {
        SourceRecordKind::FixedUrl
    };
    if kind == SourceRecordKind::VcsSnapshot && !metadata.contains_key(FETCH_ENV_REV_KEY) {
        return Err(RunError::Internal(format!("git fetcher {} is missing env.rev", derivation.name)));
    }
    let id_prefix = if kind == SourceRecordKind::VcsSnapshot {
        DERIVED_VCS_ID_PREFIX
    } else {
        DERIVED_FIXED_URL_ID_PREFIX
    };
    Ok(Some(virtual_source_record(kind, id_prefix, None, metadata)?))
}

pub(crate) fn import_constructed_store_path_source(
    logical_store_path: &str,
    physical_path: &Path,
    state_dir: &Path,
    store_prefix: &str,
) -> Result<SourceBundleImportReport, RunError> {
    let planned = store_path_source_record(StorePathSourceRequest {
        source_path: logical_store_path,
        store_prefix,
    })?;
    let materialized = materialize_source_record_from_path(&planned, physical_path, false)?;
    let manifest = assemble_source_bundle(vec![materialized], store_prefix)?;
    let report = import_source_bundle(&manifest, state_dir, true)?;
    let accepted_count = report
        .imported_count
        .checked_add(report.skipped_present_count)
        .ok_or_else(|| RunError::Internal("constructed source import count overflow".to_string()))?;
    if accepted_count != 1 || report.records.len() != 1 || !report.pinned {
        return Err(RunError::Internal(format!(
            "constructed source import expected one pinned record, got imported={} skipped={} records={} pinned={}",
            report.imported_count,
            report.skipped_present_count,
            report.records.len(),
            report.pinned
        )));
    }
    assert_eq!(accepted_count, 1);
    assert!(report.pinned);
    Ok(report)
}

fn store_path_source_record(request: StorePathSourceRequest<'_>) -> Result<SourceRecord, RunError> {
    if !request.source_path.starts_with('/') {
        return Err(RunError::Internal(format!(
            "source input path must be absolute for source bundle planning: {}",
            request.source_path
        )));
    }
    let mut metadata = BTreeMap::new();
    metadata.insert(RECORD_METADATA_SOURCE_KIND_KEY.to_string(), "pre-existing-store-path".to_string());
    metadata.insert(RECORD_METADATA_STORE_PATH_KEY.to_string(), request.source_path.to_string());
    virtual_source_record(
        SourceRecordKind::ToolchainSourceRoot,
        DERIVED_STORE_PATH_ID_PREFIX,
        Some(request.store_prefix.to_string()),
        metadata,
    )
}

fn copy_optional_env_metadata(
    env: &std::collections::HashMap<String, String>,
    metadata: &mut BTreeMap<String, String>,
    key: &str,
) {
    if let Some(value) = env.get(key) {
        metadata.insert(key.to_string(), value.clone());
    }
}

fn virtual_source_record(
    kind: SourceRecordKind,
    id_prefix: &str,
    store_prefix: Option<String>,
    metadata: BTreeMap<String, String>,
) -> Result<SourceRecord, RunError> {
    let digest = digest_virtual_source_record(&kind, &metadata)?;
    let identity = format!("{id_prefix}-{digest}");
    validate_identity(&identity)?;
    Ok(SourceRecord {
        kind,
        identity,
        store_prefix,
        adapter: None,
        metadata,
        payload_bytes: 0,
        content_blake3: digest,
        files: Vec::new(),
        store_path_attestation: None,
    })
}

fn checked_u32(count: usize, label: &str) -> Result<u32, RunError> {
    u32::try_from(count).map_err(|_| RunError::Internal(format!("{label} does not fit in u32: {count}")))
}

pub fn render_json(value: &impl Serialize) -> Result<String, RunError> {
    serde_json::to_string_pretty(value)
        .map_err(|err| RunError::Internal(format!("serializing source bundle report: {err}")))
}

pub fn cmd_source(
    action: crate::SourceAction,
    state_dir: &Path,
    output_dir: &Path,
    backend: crunch_store::StoreBackend,
    store_prefix: &str,
    is_json_output: bool,
) -> Result<(), RunError> {
    let trusted_input = match &action {
        crate::SourceAction::Bundle {
            action:
                crate::SourceBundleAction::ImportStorePath {
                    trusted_public_keys, ..
                }
                | crate::SourceBundleAction::Preflight {
                    trusted_public_keys, ..
                },
        } => trusted_public_keys.as_slice(),
        _ => &[],
    };
    let parsed_trusted = crate::trusted_keys::parse_trusted_public_keys(trusted_input)?.unwrap_or_default();
    let context = SourceBundleCliContext {
        state_dir,
        store_prefix,
        is_json_output,
        store_trust: Some(SourceStoreTrust {
            output_dir,
            backend,
            trusted_keys: &parsed_trusted,
        }),
    };
    match action {
        crate::SourceAction::Bundle { action } => cmd_source_bundle(action, &context),
    }
}

struct BootstrapProfileCliInput {
    mode: String,
    provider_archive: PathBuf,
    provider_manifest: PathBuf,
    bootstrap_sources: Vec<PathBuf>,
    stagex_source_bundle: Option<PathBuf>,
    mantle_source: Option<PathBuf>,
    vendor_deps: Option<PathBuf>,
    toolchain_source_root: Option<PathBuf>,
    lock_vendor_producer: Option<PathBuf>,
    lock_vendor_selected_table: Option<PathBuf>,
    lock_vendor_output: Option<PathBuf>,
    lock_vendor_parent_drv_path: Option<String>,
    lock_vendor_plan_digest: Option<String>,
    excluded_vendor_deps: Option<PathBuf>,
    proof_inputs: Vec<PathBuf>,
    include_bundles: Vec<PathBuf>,
    to: Option<PathBuf>,
    preflight: bool,
}

fn cmd_bootstrap_profile(
    input: BootstrapProfileCliInput,
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let mode = BootstrapSourceBundleMode::parse(&input.mode)?;
    let lock_vendor = match (
        input.lock_vendor_producer,
        input.lock_vendor_selected_table,
        input.lock_vendor_output,
        input.excluded_vendor_deps,
        input.lock_vendor_parent_drv_path,
        input.lock_vendor_plan_digest,
    ) {
        (None, None, None, None, None, None) => None,
        (
            Some(producer),
            Some(selected_table),
            Some(output),
            Some(excluded_vendor),
            Some(parent_drv_path),
            Some(canonical_plan_digest),
        ) => Some(LockVendorProfileInputs {
            producer,
            selected_table,
            output,
            excluded_vendor,
            parent_drv_path,
            canonical_plan_digest,
        }),
        _ => return Err(RunError::Internal(
            "lock-vendor profile requires --lock-vendor-producer, --lock-vendor-selected-table, --lock-vendor-output, --excluded-vendor-deps, --lock-vendor-parent-drv-path and --lock-vendor-plan-digest together".to_string(),
        )),
    };
    let supplemental_records = port.supplementary(&input.include_bundles, false)?;
    let profile_input = BootstrapSourceBundleProfileInput {
        mode,
        provider_archive: input.provider_archive,
        provider_manifest: input.provider_manifest,
        bootstrap_sources: input.bootstrap_sources,
        stagex_source_bundle: input.stagex_source_bundle,
        mantle_source: input.mantle_source,
        vendor_deps: input.vendor_deps,
        toolchain_source_root: input.toolchain_source_root,
        proof_inputs: input.proof_inputs,
        supplemental_records,
        lock_vendor,
    };
    let manifest = port.bootstrap(&profile_input, context.store_prefix)?;
    let (observations, preflight) = observe_bootstrap_profile_effects(
        &manifest,
        input.to.as_deref(),
        input.preflight,
        context.state_dir,
        context.store_trust.as_ref(),
        plan,
        port,
    )?;
    let ready = preflight.as_ref().is_none_or(source_offline_preflight_is_ready);
    let terminal = classify_source_plan(plan, &observations, (!ready).then_some(RunError::Reported(1)));
    if !matches!(&terminal, Ok(()) | Err(RunError::Reported(1))) {
        return terminal;
    }
    if let Some(report) = preflight {
        if context.is_json_output {
            println!("{}", port.render(&report)?);
        } else {
            print_offline_preflight_report(&report, false)?;
        }
        return terminal;
    }
    let report = bootstrap_source_bundle_profile_report(&manifest, mode)?;
    if context.is_json_output {
        println!("{}", port.render(&report)?);
    } else {
        print_bootstrap_profile_report(&report, false)?;
    }
    terminal
}

fn observe_bootstrap_profile_effects(
    manifest: &SourceBundleManifest,
    published_path: Option<&Path>,
    run_preflight: bool,
    state_dir: &Path,
    trust: Option<&SourceStoreTrust<'_>>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(Vec<mantle_application_contract::Observation>, Option<SourceOfflinePreflightReport>), RunError> {
    let mut observations = vec![source_manifest_observation(manifest, None)?];
    if let Some(path) = published_path {
        port.publish(path, manifest, true)?;
        let bytes = port.published_bytes(path)?;
        observations.push(source_observation(
            "source-publication",
            mantle_application_contract::EffectKind::WriteFiles,
            Some("source-bundle"),
            mantle_application_contract::EffectMeasure::Bytes(bytes),
            None,
        ));
    }
    let preflight = if run_preflight {
        let report = port.preflight_manifest(manifest, state_dir, trust)?;
        let ready = source_offline_preflight_is_ready(&report);
        observations.push(source_observation(
            "source-state",
            mantle_application_contract::EffectKind::ReadFiles,
            ready.then_some("source-state"),
            mantle_application_contract::EffectMeasure::Items(
                report
                    .record_count
                    .saturating_sub(checked_u32(report.missing_records.len(), "missing source records")?),
            ),
            (!ready).then_some(SOURCE_PREFLIGHT_NOT_READY_CODE),
        ));
        Some(report)
    } else {
        None
    };
    if let Some(path) = published_path {
        let bytes = port.confirm_bundle(path, manifest).map_err(|error| {
            classified_source_port_failure(
                plan,
                &observations,
                "source-readback",
                mantle_application_contract::EffectKind::ReadFiles,
                mantle_application_contract::EffectMeasure::Bytes(0),
                "source-bundle-readback-mismatch",
                error,
            )
        })?;
        observations.push(source_observation(
            "source-readback",
            mantle_application_contract::EffectKind::ReadFiles,
            Some("source-bundle"),
            mantle_application_contract::EffectMeasure::Bytes(bytes),
            None,
        ));
    }
    Ok((observations, preflight))
}

type ProfileRecordRefresh = fn(
    SourceBundleManifest,
    SourceRecord,
    Vec<SourceRecord>,
) -> Result<(SourceBundleManifest, MantleSourceRefreshReport), RunError>;

fn cmd_refresh_mantle_source(
    from: &Path,
    mantle_source: &Path,
    include_bundles: &[PathBuf],
    to: &Path,
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    cmd_refresh_profile_record(
        RefreshProfileRecordRequest {
            from,
            replacement_path: mantle_source,
            profile: SourceRecordRefreshProfile {
                kind: SourceRecordKind::LocalPath,
                class: BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE,
                planner: plan_source_built_mantle_source_refresh,
            },
            include_bundles,
            to,
            context,
            plan,
        },
        port,
    )
}

fn cmd_refresh_vendor_inputs(
    from: &Path,
    vendor_inputs: &Path,
    include_bundles: &[PathBuf],
    to: &Path,
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    cmd_refresh_profile_record(
        RefreshProfileRecordRequest {
            from,
            replacement_path: vendor_inputs,
            profile: SourceRecordRefreshProfile {
                kind: SourceRecordKind::PackageMirror,
                class: BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS,
                planner: plan_source_built_vendor_inputs_refresh,
            },
            include_bundles,
            to,
            context,
            plan,
        },
        port,
    )
}

struct SourceRecordRefreshProfile {
    kind: SourceRecordKind,
    class: &'static str,
    planner: ProfileRecordRefresh,
}

struct RefreshProfileRecordRequest<'a> {
    from: &'a Path,
    replacement_path: &'a Path,
    profile: SourceRecordRefreshProfile,
    include_bundles: &'a [PathBuf],
    to: &'a Path,
    context: &'a SourceBundleCliContext<'a>,
    plan: &'a mantle_application_contract::EffectPlan,
}

fn cmd_refresh_profile_record(
    request: RefreshProfileRecordRequest<'_>,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let RefreshProfileRecordRequest {
        from,
        replacement_path,
        profile,
        include_bundles,
        to,
        context,
        plan,
    } = request;
    if from == to {
        return Err(RunError::Internal("source-built profile refresh input and output paths must differ".to_string()));
    }
    let (manifest, input_bytes, source_records_dir) = port.read_with_records_dir(from)?;
    let input = source_manifest_observation(&manifest, Some(input_bytes))?;
    let original = require_single_profile_record(&manifest, profile.class)?;
    let replacement = port.refreshed_record(
        replacement_path,
        profile.kind.clone(),
        &original.identity,
        profile.class,
        &manifest.store_prefix,
    )?;
    let supplemental_records = port.supplementary(include_bundles, true)?;
    let (refreshed, report) = (profile.planner)(manifest, replacement, supplemental_records)?;
    let target_records_dir = source_records_dir.unwrap_or_else(|| {
        let parent = to.parent().filter(|candidate| !candidate.as_os_str().is_empty()).unwrap_or(Path::new("."));
        parent.join(SHARED_SOURCE_RECORDS_DIR_NAME)
    });
    let write_stats = port.publish_shared(to, &target_records_dir, &refreshed, false)?;
    let bytes = write_stats.bytes_written.max(port.published_bytes(to)?);
    let published = source_observation(
        "source-publication",
        mantle_application_contract::EffectKind::WriteFiles,
        Some("source-bundle"),
        mantle_application_contract::EffectMeasure::Bytes(bytes),
        None,
    );
    let readback_bytes = port.confirm_bundle(to, &refreshed).map_err(|error| {
        classified_source_port_failure(
            plan,
            &[input.clone(), published.clone()],
            "source-readback",
            mantle_application_contract::EffectKind::ReadFiles,
            mantle_application_contract::EffectMeasure::Bytes(0),
            "source-bundle-readback-mismatch",
            error,
        )
    })?;
    let readback = source_observation(
        "source-readback",
        mantle_application_contract::EffectKind::ReadFiles,
        Some("source-bundle"),
        mantle_application_contract::EffectMeasure::Bytes(readback_bytes),
        None,
    );
    classify_source_plan(plan, &[input, published, readback], None)?;
    if context.is_json_output {
        println!("{}", port.render(&report)?);
        return Ok(());
    }
    print_mantle_source_refresh_report(&report, false)
}

fn read_refresh_supplemental_bundle_records(paths: &[PathBuf]) -> Result<Vec<SourceRecord>, RunError> {
    let mut records = Vec::new();
    for path in paths {
        let manifest = read_source_bundle(path)?;
        records
            .try_reserve(manifest.records.len())
            .map_err(|error| RunError::Internal(format!("reserving refresh source records: {error}")))?;
        for record in manifest.records {
            if record.metadata.contains_key(RECORD_METADATA_PROFILE_CLASS_KEY) {
                return Err(RunError::Internal(format!(
                    "refresh bundle {} contains classified authority '{}'",
                    path.display(),
                    record.identity
                )));
            }
            if source_record_is_fetcher_input(&record) {
                records.push(record);
            }
        }
    }
    merge_identical_source_records(records)
}

fn read_supplemental_bundle_records(paths: &[PathBuf]) -> Result<Vec<SourceRecord>, RunError> {
    let mut records = Vec::new();
    for path in paths {
        let manifest = read_source_bundle(path)?;
        records
            .try_reserve(manifest.records.len())
            .map_err(|error| RunError::Internal(format!("reserving supplemental source records: {error}")))?;
        records.extend(manifest.records.into_iter().filter(source_record_is_fetcher_input));
    }
    merge_identical_source_records(records)
}

fn merge_identical_source_records(records: Vec<SourceRecord>) -> Result<Vec<SourceRecord>, RunError> {
    let mut records_by_identity = BTreeMap::new();
    for record in records {
        if let Some(existing) = records_by_identity.get(&record.identity) {
            if existing != &record {
                return Err(RunError::Internal(format!(
                    "supplemental source identity '{}' has conflicting records",
                    record.identity
                )));
            }
            continue;
        }
        if records_by_identity.len() >= MAX_SOURCE_RECORDS {
            return Err(RunError::Internal(format!("supplemental source record count exceeds {MAX_SOURCE_RECORDS}")));
        }
        records_by_identity.insert(record.identity.clone(), record);
    }
    let merged = records_by_identity.into_values().collect::<Vec<_>>();
    assert!(merged.len() <= MAX_SOURCE_RECORDS);
    debug_assert!(merged.windows(2).all(|pair| pair[0].identity < pair[1].identity));
    Ok(merged)
}

// r[impl application_architecture.effect_observation_boundary]
/// Admit all phases from the CLI declaration, before any source read or write.
fn source_action_declaration(
    action: &crate::SourceBundleAction,
) -> (mantle_application_contract::SourceBundleEffectAction, usize) {
    use mantle_application_contract::SourceBundleEffectAction as Action;
    match action {
        crate::SourceBundleAction::Plan {
            sources,
            build_roots,
            import_paths,
        } => (Action::Plan, sources.len().saturating_add(build_roots.len()).saturating_add(import_paths.len())),

        crate::SourceBundleAction::Export {
            sources,
            build_roots,
            import_paths,
            cached_fetches,
            fetch_missing,
            ..
        } => (
            Action::Export {
                fetch_missing: *fetch_missing,
            },
            sources
                .len()
                .saturating_add(build_roots.len())
                .saturating_add(import_paths.len())
                .saturating_add(cached_fetches.len()),
        ),
        crate::SourceBundleAction::BootstrapProfile {
            bootstrap_sources,
            proof_inputs,
            include_bundles,
            stagex_source_bundle,
            mantle_source,
            vendor_deps,
            toolchain_source_root,
            lock_vendor_producer,
            lock_vendor_selected_table,
            lock_vendor_output,
            excluded_vendor_deps,
            to,
            preflight,
            ..
        } => (
            Action::BootstrapProfile {
                publish: to.is_some(),
                preflight: *preflight,
            },
            2usize
                .saturating_add(bootstrap_sources.len())
                .saturating_add(proof_inputs.len())
                .saturating_add(include_bundles.len())
                .saturating_add(
                    [
                        stagex_source_bundle,
                        mantle_source,
                        vendor_deps,
                        toolchain_source_root,
                        lock_vendor_producer,
                        lock_vendor_selected_table,
                        lock_vendor_output,
                        excluded_vendor_deps,
                    ]
                    .iter()
                    .filter(|path| path.is_some())
                    .count(),
                ),
        ),
        crate::SourceBundleAction::RefreshMantleSource { include_bundles, .. }
        | crate::SourceBundleAction::RefreshVendorInputs { include_bundles, .. } => {
            (Action::Refresh, 2usize.saturating_add(include_bundles.len()))
        }
        crate::SourceBundleAction::List { .. } => (Action::List, 1),
        crate::SourceBundleAction::Import { pin, .. } => (Action::Import { pin: *pin }, 1),
        crate::SourceBundleAction::ImportStorePath { pin, .. } => (Action::Import { pin: *pin }, 2),
        crate::SourceBundleAction::HydrateSelfBuild { lock_vendor_output, .. } => {
            (Action::Hydrate, 1 + usize::from(lock_vendor_output.is_some()))
        }
        crate::SourceBundleAction::Verify { imported, .. } => (Action::Verify { imported: *imported }, 1),
        crate::SourceBundleAction::Preflight {
            build_roots,
            import_paths,
            ..
        } => (Action::Preflight, build_roots.len().saturating_add(import_paths.len())),
    }
}

fn source_cli_effect_plan(
    action: &crate::SourceBundleAction,
) -> Result<mantle_application_contract::EffectPlan, RunError> {
    let (operation, declared_count) = source_action_declaration(action);
    let declared_input_count = u32::try_from(declared_count)
        .map_err(|_| RunError::Internal("source effect declared input count exceeds u32".to_string()))?;
    mantle_application_contract::plan_source_bundle_effects(mantle_application_contract::SourceBundleEffectRequest {
        action: operation,
        declared_input_count,
    })
    .map_err(|blocker| match blocker {
        mantle_application_contract::SourceProvenanceBlocker::Domain(domain) => {
            RunError::Internal(format!("source effect plan {}: {}", domain.code, domain.message))
        }
        other => RunError::Internal(format!("source effect plan blocked: {other:?}")),
    })
}

fn source_observation(
    effect_id: &str,
    kind: mantle_application_contract::EffectKind,
    output: Option<&str>,
    usage: mantle_application_contract::EffectMeasure,
    failure_code: Option<&str>,
) -> mantle_application_contract::Observation {
    mantle_application_contract::Observation {
        effect_id: mantle_application_contract::EffectId(effect_id.to_string()),
        kind,
        status: if failure_code.is_some() {
            mantle_application_contract::ObservationStatus::Failed
        } else {
            mantle_application_contract::ObservationStatus::Succeeded
        },
        output: match output {
            Some(identity) => mantle_application_contract::EffectOutput::Identity(identity.to_string()),
            None => mantle_application_contract::EffectOutput::None,
        },
        usage,
        diagnostics_code: failure_code.map(str::to_string),
    }
}

fn source_manifest_observation(
    manifest: &SourceBundleManifest,
    read_bytes: Option<u64>,
) -> Result<mantle_application_contract::Observation, RunError> {
    let observed_bytes = if let Some(bytes) = read_bytes {
        bytes
    } else {
        manifest.records.iter().try_fold(0u64, |sum, record| {
            sum.checked_add(record.payload_bytes)
                .ok_or_else(|| RunError::Internal("source manifest observed payload bytes overflow".to_string()))
        })?
    };
    Ok(source_observation(
        "source-input",
        mantle_application_contract::EffectKind::ReadFiles,
        Some(&manifest.format),
        mantle_application_contract::EffectMeasure::Bytes(observed_bytes),
        None,
    ))
}

fn classify_source_plan(
    plan: &mantle_application_contract::EffectPlan,
    observations: &[mantle_application_contract::Observation],
    recorded_failure: Option<RunError>,
) -> Result<(), RunError> {
    match mantle_application_contract::classify_observations(plan, observations) {
        mantle_application_contract::ApplicationOutcome::Completed if recorded_failure.is_none() => Ok(()),
        mantle_application_contract::ApplicationOutcome::Failed { .. } => Err(recorded_failure.unwrap_or_else(|| {
            RunError::Internal("source effect failed without a recorded adapter failure".to_string())
        })),
        other => Err(RunError::Internal(format!("source effect observations contradict plan: {other:?}"))),
    }
}

/// A failed adapter observation can end a partial plan, but must never be
/// translated into successful evidence. Preserve the adapter's CLI diagnostic.
fn classified_source_port_failure(
    plan: &mantle_application_contract::EffectPlan,
    prior: &[mantle_application_contract::Observation],
    effect_id: &str,
    kind: mantle_application_contract::EffectKind,
    usage: mantle_application_contract::EffectMeasure,
    code: &str,
    error: RunError,
) -> RunError {
    let mut observed = Vec::with_capacity(prior.len().saturating_add(1));
    observed.extend_from_slice(prior);
    observed.push(source_observation(effect_id, kind, None, usage, Some(code)));
    match mantle_application_contract::classify_observations(plan, &observed) {
        mantle_application_contract::ApplicationOutcome::Completed => {
            RunError::Internal(format!("source {effect_id} adapter failure classified as success"))
        }
        _ => error,
    }
}

fn cmd_source_bundle(action: crate::SourceBundleAction, context: &SourceBundleCliContext<'_>) -> Result<(), RunError> {
    let plan = source_cli_effect_plan(&action)?;
    let mut port = SourceBundleFilePort;
    match action {
        crate::SourceBundleAction::Plan {
            sources,
            build_roots,
            import_paths,
        } => cmd_plan_source_bundle(&sources, &build_roots, &import_paths, context, &plan, &mut port),
        crate::SourceBundleAction::Export {
            sources,
            build_roots,
            import_paths,
            cached_fetches,
            to,
            fetch_missing,
        } => cmd_export_source_bundle(
            &sources,
            &build_roots,
            &import_paths,
            &cached_fetches,
            &to,
            fetch_missing,
            context,
            &plan,
            &mut port,
        ),
        crate::SourceBundleAction::BootstrapProfile {
            mode,
            provider_archive,
            provider_manifest,
            bootstrap_sources,
            stagex_source_bundle,
            mantle_source,
            vendor_deps,
            toolchain_source_root,
            lock_vendor_producer,
            lock_vendor_selected_table,
            lock_vendor_output,
            lock_vendor_parent_drv_path,
            lock_vendor_plan_digest,
            excluded_vendor_deps,
            proof_inputs,
            include_bundles,
            to,
            preflight,
        } => cmd_bootstrap_profile(
            BootstrapProfileCliInput {
                mode,
                provider_archive,
                provider_manifest,
                bootstrap_sources,
                stagex_source_bundle,
                mantle_source,
                vendor_deps,
                toolchain_source_root,
                lock_vendor_producer,
                lock_vendor_selected_table,
                lock_vendor_output,
                lock_vendor_parent_drv_path,
                lock_vendor_plan_digest,
                excluded_vendor_deps,
                proof_inputs,
                include_bundles,
                to,
                preflight,
            },
            context,
            &plan,
            &mut port,
        ),
        crate::SourceBundleAction::RefreshMantleSource {
            from,
            mantle_source,
            include_bundles,
            to,
        } => cmd_refresh_mantle_source(&from, &mantle_source, &include_bundles, &to, context, &plan, &mut port),
        crate::SourceBundleAction::RefreshVendorInputs {
            from,
            vendor_inputs,
            include_bundles,
            to,
        } => cmd_refresh_vendor_inputs(&from, &vendor_inputs, &include_bundles, &to, context, &plan, &mut port),
        crate::SourceBundleAction::List { from } => cmd_list_source_bundle(&from, context, &plan, &mut port),
        crate::SourceBundleAction::Import { from, pin } => {
            cmd_import_source_bundle(&from, pin, context, &plan, &mut port)
        }
        crate::SourceBundleAction::ImportStorePath {
            logical, physical, pin, ..
        } => cmd_import_signed_store_path(&logical, &physical, pin, context, &plan, &mut port),
        crate::SourceBundleAction::HydrateSelfBuild {
            from,
            expected_manifest_blake3,
            checkout,
            lock_vendor_output,
            lock_vendor_parent_drv_path,
            lock_vendor_plan_digest,
        } => cmd_hydrate_self_build_source_bundle(
            &from,
            &expected_manifest_blake3,
            &checkout,
            lock_vendor_output.as_deref(),
            lock_vendor_parent_drv_path.as_deref(),
            lock_vendor_plan_digest.as_deref(),
            context,
            &plan,
            &mut port,
        ),
        crate::SourceBundleAction::Verify { from, imported } => {
            cmd_verify_source_bundle(&from, imported, context, &plan, &mut port)
        }
        crate::SourceBundleAction::Preflight {
            build_roots,
            import_paths,
            ..
        } => cmd_preflight_source_bundle(&build_roots, &import_paths, context, &plan, &mut port),
    }
}

fn cmd_plan_source_bundle(
    sources: &[String],
    build_roots: &[PathBuf],
    import_paths: &[PathBuf],
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let manifest = port.capture(sources, build_roots, import_paths, context.store_prefix)?;
    let observation = source_manifest_observation(&manifest, None)?;
    let report = plan_report(&manifest)?;
    classify_source_plan(plan, &[observation], None)?;
    if context.is_json_output {
        println!("{}", port.render(&report)?);
        return Ok(());
    }
    print_plan_report(&report, false)
}

fn cmd_export_source_bundle(
    sources: &[String],
    build_roots: &[PathBuf],
    import_paths: &[PathBuf],
    cached_fetches: &[String],
    to: &Path,
    fetch_missing: bool,
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let (manifest, fetch_calls) =
        port.export(sources, build_roots, import_paths, context, cached_fetches, fetch_missing)?;
    let mut observations = Vec::with_capacity(plan.effects.len());
    observations.push(source_manifest_observation(&manifest, None)?);
    if fetch_missing {
        observations.push(source_observation(
            "source-connected-fetch",
            mantle_application_contract::EffectKind::UseNetwork,
            None,
            mantle_application_contract::EffectMeasure::Calls(fetch_calls),
            None,
        ));
    }
    port.publish(to, &manifest, true)?;
    let written_bytes = port.published_bytes(to)?;
    observations.push(source_observation(
        "source-publication",
        mantle_application_contract::EffectKind::WriteFiles,
        Some("source-bundle"),
        mantle_application_contract::EffectMeasure::Bytes(written_bytes),
        None,
    ));
    let readback_bytes = port.confirm_bundle(to, &manifest).map_err(|error| {
        classified_source_port_failure(
            plan,
            &observations,
            "source-readback",
            mantle_application_contract::EffectKind::ReadFiles,
            mantle_application_contract::EffectMeasure::Bytes(0),
            "source-bundle-readback-mismatch",
            error,
        )
    })?;
    observations.push(source_observation(
        "source-readback",
        mantle_application_contract::EffectKind::ReadFiles,
        Some("source-bundle"),
        mantle_application_contract::EffectMeasure::Bytes(readback_bytes),
        None,
    ));
    let report = plan_report(&manifest)?;
    classify_source_plan(plan, &observations, None)?;
    if context.is_json_output {
        println!("{}", port.render(&report)?);
        return Ok(());
    }
    print_plan_report(&report, false)
}

fn cmd_list_source_bundle(
    from: &Path,
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let (manifest, input_bytes) = port.read(from)?;
    let observation = source_manifest_observation(&manifest, Some(input_bytes))?;
    let report = list_source_bundle(&manifest)?;
    classify_source_plan(plan, &[observation], None)?;
    if context.is_json_output {
        println!("{}", port.render(&report)?);
        return Ok(());
    }
    print_plan_report(&report, false)
}

fn cmd_import_source_bundle(
    from: &Path,
    pin: bool,
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let (manifest, input_bytes) = port.read(from)?;
    if manifest.records.iter().any(|record| record.store_path_attestation.is_some()) {
        return Err(RunError::Internal(
            "attested store roots require import-store-path with explicit trusted public keys and physical output"
                .to_string(),
        ));
    }
    import_verified_source_manifest(&manifest, input_bytes, pin, context, plan, port)
}

fn cmd_import_signed_store_path(
    logical: &str,
    physical: &Path,
    pin: bool,
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let trust = context
        .store_trust
        .as_ref()
        .ok_or_else(|| RunError::Internal("signed store path requires explicit trusted store authority".to_string()))?;
    let expected_physical = offline_cache_physical_path(logical, trust.output_dir, context.store_prefix)?;
    if physical != expected_physical {
        return Err(RunError::Internal(format!(
            "signed store path physical location must be {}",
            expected_physical.display()
        )));
    }
    let attestation = verify_signed_store_root(logical, context.state_dir, context.store_prefix, trust)?;
    let mut record = store_path_source_record(StorePathSourceRequest {
        source_path: logical,
        store_prefix: context.store_prefix,
    })?;
    record.content_blake3 = digest_attested_store_path_record(&record.kind, &record.metadata, &attestation)?;
    record.store_path_attestation = Some(attestation.clone());
    let manifest = assemble_source_bundle(vec![record], context.store_prefix)?;
    import_verified_source_manifest(&manifest, attestation.nar_size, pin, context, plan, port)
}

fn import_verified_source_manifest(
    manifest: &SourceBundleManifest,
    input_bytes: u64,
    pin: bool,
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let input_observation = source_manifest_observation(manifest, Some(input_bytes))?;
    let report = port.import(manifest, context.state_dir, pin)?;
    let accounted = validated_import_accounting(&report)?;
    let publication = source_observation(
        "source-publication",
        mantle_application_contract::EffectKind::WriteFiles,
        Some("source-state"),
        mantle_application_contract::EffectMeasure::Items(accounted),
        None,
    );
    let recorded = port.confirm_state(manifest, context.state_dir, pin).map_err(|error| {
        classified_source_port_failure(
            plan,
            &[input_observation.clone(), publication.clone()],
            "source-state",
            mantle_application_contract::EffectKind::ReadFiles,
            mantle_application_contract::EffectMeasure::Items(0),
            "source-bundle-import-incomplete",
            error,
        )
    })?;
    let readback = source_observation(
        "source-state",
        mantle_application_contract::EffectKind::ReadFiles,
        Some("source-state"),
        mantle_application_contract::EffectMeasure::Items(recorded),
        None,
    );
    classify_source_plan(plan, &[input_observation, publication, readback], None)?;
    if context.is_json_output {
        println!("{}", port.render(&report)?);
        return Ok(());
    }
    print_import_report(&report, false)
}

fn validated_import_accounting(report: &SourceBundleImportReport) -> Result<u32, RunError> {
    let declared_records = u32::try_from(report.records.len())
        .map_err(|_| RunError::Internal("source bundle declares more records than u32".to_string()))?;
    let accounted_records = report.imported_count.saturating_add(report.skipped_present_count);
    if accounted_records != declared_records {
        return Err(RunError::Internal(format!(
            "source bundle import accounted for {accounted_records} of {declared_records} declared records"
        )));
    }
    Ok(accounted_records)
}

/// Diagnostic code reported when a preflight is not ready.
const SOURCE_PREFLIGHT_NOT_READY_CODE: &str = "source-preflight-not-ready";

fn cmd_hydrate_self_build_source_bundle(
    from: &Path,
    expected_manifest_blake3: &str,
    checkout: &Path,
    lock_vendor_output: Option<&Path>,
    parent_drv_path: Option<&str>,
    canonical_plan_digest: Option<&str>,
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let (manifest, input_bytes) = port.read(from)?;
    let input = source_manifest_observation(&manifest, Some(input_bytes))?;
    let report = if manifest.records.iter().any(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION)
    }) {
        let output = lock_vendor_output.ok_or_else(|| {
            RunError::Internal(
                "lock-vendor hydration requires --lock-vendor-output (the separately realized producer output)"
                    .to_string(),
            )
        })?;
        let (Some(parent_drv_path), Some(canonical_plan_digest)) = (parent_drv_path, canonical_plan_digest) else {
            return Err(RunError::Internal(
                "lock-vendor hydration requires --lock-vendor-parent-drv-path and --lock-vendor-plan-digest"
                    .to_string(),
            ));
        };
        port.hydrate_lock_vendor(
            &manifest,
            expected_manifest_blake3,
            checkout,
            context.state_dir,
            output,
            parent_drv_path,
            canonical_plan_digest,
        )?
    } else {
        if lock_vendor_output.is_some() || parent_drv_path.is_some() || canonical_plan_digest.is_some() {
            return Err(RunError::Internal(
                "lock-vendor hydration flags require a lock-vendor profile manifest".to_string(),
            ));
        }
        port.hydrate(&manifest, expected_manifest_blake3, checkout, context.state_dir)?
    };
    let vendor_bytes = port.confirm_vendor(&manifest, checkout).map_err(|error| {
        classified_source_port_failure(
            plan,
            std::slice::from_ref(&input),
            "source-vendor-hydration",
            mantle_application_contract::EffectKind::WriteFiles,
            mantle_application_contract::EffectMeasure::Bytes(0),
            "source-bundle-hydration-incomplete",
            error,
        )
    })?;
    let vendor = source_observation(
        "source-vendor-hydration",
        mantle_application_contract::EffectKind::WriteFiles,
        Some("vendor-deps"),
        mantle_application_contract::EffectMeasure::Bytes(vendor_bytes),
        None,
    );
    let recorded = port.confirm_state(&manifest, context.state_dir, true).map_err(|error| {
        classified_source_port_failure(
            plan,
            &[input.clone(), vendor.clone()],
            "source-state",
            mantle_application_contract::EffectKind::ReadFiles,
            mantle_application_contract::EffectMeasure::Items(0),
            "source-bundle-hydration-incomplete",
            error,
        )
    })?;
    let state = source_observation(
        "source-state",
        mantle_application_contract::EffectKind::ReadFiles,
        Some("source-state"),
        mantle_application_contract::EffectMeasure::Items(recorded),
        None,
    );
    classify_source_plan(plan, &[input, vendor, state], None)?;
    if context.is_json_output {
        println!("{}", port.render(&report)?);
        return Ok(());
    }
    print_self_build_hydration_report(&report, false)
}

fn cmd_verify_source_bundle(
    from: &Path,
    imported: bool,
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let (manifest, input_bytes) = port.read(from)?;
    let input = source_manifest_observation(&manifest, Some(input_bytes))?;
    let report = if imported {
        port.verify_state(&manifest, context.state_dir)?
    } else {
        SourceBundleVerifyReport {
            manifest_blake3: manifest.manifest_blake3.clone(),
            ready_class: SourceReadiness::Ready,
            missing_records: Vec::new(),
            stale_records: Vec::new(),
            unsupported_records: Vec::new(),
            untrusted_records: Vec::new(),
            non_claim: SOURCE_BUNDLE_NON_CLAIM,
        }
    };
    let mut observations = vec![input];
    if imported {
        // Missing or stale state is readiness, not an exit failure.
        let present = manifest.records.len().saturating_sub(report.missing_records.len());
        observations.push(source_observation(
            "source-state",
            mantle_application_contract::EffectKind::ReadFiles,
            Some("source-state"),
            mantle_application_contract::EffectMeasure::Items(checked_u32(present, "observed source state")?),
            None,
        ));
    }
    classify_source_plan(plan, &observations, None)?;
    if context.is_json_output {
        println!("{}", port.render(&report)?);
        return Ok(());
    }
    print_verify_report(&report, false)
}

fn cmd_preflight_source_bundle(
    build_roots: &[PathBuf],
    import_paths: &[PathBuf],
    context: &SourceBundleCliContext<'_>,
    plan: &mantle_application_contract::EffectPlan,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let report = port.preflight_roots(build_roots, import_paths, context)?;
    let observed_bytes = report.records.iter().try_fold(0u64, |sum, record| {
        sum.checked_add(record.payload_bytes)
            .ok_or_else(|| RunError::Internal("preflight observed payload bytes overflow".to_string()))
    })?;
    let read = source_observation(
        "source-input",
        mantle_application_contract::EffectKind::ReadFiles,
        Some(report.format),
        mantle_application_contract::EffectMeasure::Bytes(observed_bytes),
        None,
    );
    let ready = source_offline_preflight_is_ready(&report);
    let state = source_observation(
        "source-state",
        mantle_application_contract::EffectKind::ReadFiles,
        ready.then_some("source-state"),
        mantle_application_contract::EffectMeasure::Items(
            report
                .record_count
                .saturating_sub(checked_u32(report.missing_records.len(), "missing source records")?),
        ),
        (!ready).then_some(SOURCE_PREFLIGHT_NOT_READY_CODE),
    );
    let terminal = classify_source_plan(plan, &[read, state], (!ready).then_some(RunError::Reported(1)));
    if !matches!(&terminal, Ok(()) | Err(RunError::Reported(1))) {
        return terminal;
    }
    if context.is_json_output {
        println!("{}", port.render(&report)?);
    } else {
        print_offline_preflight_report(&report, false)?;
    }
    terminal
}

fn plan_from_cli_inputs(
    sources: &[String],
    build_roots: &[PathBuf],
    import_paths: &[PathBuf],
    store_prefix: &str,
) -> Result<SourceBundleManifest, RunError> {
    let specs = sources.iter().map(|source| parse_source_spec(source)).collect::<Result<Vec<_>, _>>()?;
    if build_roots.is_empty() {
        return plan_source_bundle(&specs, store_prefix);
    }
    let evaluation_paths = crate::build_cmd::build_import_paths(import_paths)?;
    let mut records = canonicalize_source_specs(&specs, store_prefix)?;
    records.extend(collect_build_source_records_from_files(build_roots, &evaluation_paths, store_prefix)?);
    assemble_source_bundle(records, store_prefix)
}

fn export_from_cli_inputs(
    sources: &[String],
    build_roots: &[PathBuf],
    import_paths: &[PathBuf],
    cached_fetches: &[String],
    store_prefix: &str,
    state_dir: &Path,
    fetch_missing: bool,
) -> Result<(SourceBundleManifest, u32), RunError> {
    let specs = sources.iter().map(|source| parse_source_spec(source)).collect::<Result<Vec<_>, _>>()?;
    if fetch_missing && !cached_fetches.is_empty() {
        return Err(RunError::Internal("--cached-fetch cannot be combined with --fetch-missing".to_string()));
    }
    if build_roots.is_empty() {
        if !cached_fetches.is_empty() {
            return Err(RunError::Internal(
                "--cached-fetch requires --build-root with pinned fetch records".to_string(),
            ));
        }
        return Ok((plan_source_bundle(&specs, store_prefix)?, 0));
    }
    let evaluation_paths = crate::build_cmd::build_import_paths(import_paths)?;
    let derived_records = collect_build_source_records_from_files(build_roots, &evaluation_paths, store_prefix)?;
    let mut available_sources = read_imported_source_records(state_dir)?;
    let mut records = canonicalize_source_specs(&specs, store_prefix)?;
    let expected = normalize_source_records(derived_records)?;
    let mut cached = BTreeMap::<String, PathBuf>::new();
    if !cached_fetches.is_empty() {
        let expected_urls = expected
            .iter()
            .filter(|record| record.kind == SourceRecordKind::FixedUrl)
            .filter_map(|record| record.metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str))
            .collect::<BTreeSet<_>>();
        for mapping in cached_fetches {
            let (url, filename) = resolve_cached_fetch_mapping(mapping, &expected_urls)?;
            let parsed = Url::parse(url)
                .map_err(|error| RunError::Internal(format!("invalid cached fetch URL {url}: {error}")))?;
            if parsed.scheme() != "https" {
                return Err(RunError::Internal(format!(
                    "cached fetch requires a pinned HTTPS URL and an absolute local file: {mapping}"
                )));
            }
            if cached.insert(url.to_string(), PathBuf::from(filename)).is_some() {
                return Err(RunError::Internal(format!("duplicate cached fetch URL: {url}")));
            }
        }
    }
    let mut used_cached = BTreeSet::<String>::new();
    for record in &expected {
        let Some(url) = record.metadata.get(RECORD_METADATA_URL_KEY) else {
            continue;
        };
        let Some(path) = cached.get(url) else {
            continue;
        };
        if record.kind != SourceRecordKind::FixedUrl {
            return Err(RunError::Internal(format!(
                "cached fetch URL {url} does not identify a fixed-output URL source"
            )));
        }
        used_cached.insert(url.clone());
        let materialized = materialize_cached_fetch_record(record, path)?;
        available_sources.retain(|existing| existing.identity != record.identity);
        available_sources.push(materialized);
    }
    if let Some(unmatched) = cached.keys().find(|url| !used_cached.contains(*url)) {
        return Err(RunError::Internal(format!(
            "cached fetch URL does not match a pinned fixed-output source in --build-root: {unmatched}"
        )));
    }
    let mut fetch_calls = 0;
    if fetch_missing {
        records.extend(materialize_export_records_with_connected_fetch(
            &expected,
            &available_sources,
            &mut fetch_calls,
        )?);
    } else {
        records.extend(materialize_export_records(&expected, &available_sources)?);
    }
    Ok((assemble_source_bundle(records, store_prefix)?, fetch_calls))
}

fn resolve_cached_fetch_mapping<'a>(
    mapping: &'a str,
    expected_urls: &BTreeSet<&str>,
) -> Result<(&'a str, &'a str), RunError> {
    let mut matched = None;
    let mut invalid_path = false;
    for (separator, _) in mapping.match_indices('=') {
        let url = &mapping[..separator];
        if !expected_urls.contains(url) {
            continue;
        }
        let filename = &mapping[separator + 1..];
        if filename.is_empty() || !Path::new(filename).is_absolute() {
            invalid_path = true;
            continue;
        }
        if matched.is_some() {
            return Err(RunError::Internal(format!("ambiguous --cached-fetch mapping: {mapping}")));
        }
        matched = Some((url, filename));
    }
    matched.ok_or_else(|| {
        if invalid_path {
            RunError::Internal(format!(
                "cached fetch requires a pinned HTTPS URL and an absolute local file: {mapping}"
            ))
        } else if !mapping.contains('=') {
            RunError::Internal(format!("invalid --cached-fetch mapping (expected URL=ABSOLUTE_FILE): {mapping}"))
        } else {
            RunError::Internal(format!(
                "cached fetch URL does not match a pinned fixed-output source in --build-root: {mapping}"
            ))
        }
    })
}

fn materialize_cached_fetch_record(record: &SourceRecord, path: &Path) -> Result<SourceRecord, RunError> {
    let url = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("cached fetch {} is missing its pinned URL", record.identity)))?;
    if record.kind != SourceRecordKind::FixedUrl
        || record.metadata.get(RECORD_METADATA_HASH_MODE_KEY).map(String::as_str) != Some("flat")
    {
        return Err(RunError::Internal(format!("cached fetch URL {url} requires a pinned flat fixed-output URL")));
    }
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| RunError::Internal(format!("reading cached fetch {}: {error}", path.display())))?;
    if !metadata.is_file() {
        return Err(RunError::Internal(format!("cached fetch must be a regular file: {}", path.display())));
    }
    let materialized = materialize_source_record_from_path(record, path, false)?;
    // Hash the captured record, not the caller's path: a changing archive must
    // not be pinned under the immutable upstream URL after capture.
    verify_imported_record_fixed_output(record, &materialized)?;
    Ok(materialized)
}

fn collect_build_source_records_from_files(
    build_roots: &[PathBuf],
    resolved_import_paths: &[OsString],
    store_prefix: &str,
) -> Result<Vec<SourceRecord>, RunError> {
    if build_roots.is_empty() || build_roots.len() > MAX_DERIVED_SOURCE_WALK_NODES {
        return Err(RunError::Internal(format!(
            "source bundle build-root count must be within 1..={MAX_DERIVED_SOURCE_WALK_NODES}"
        )));
    }
    let mut walker = DerivationFileSourceWalker::new(resolved_import_paths, store_prefix);
    for build_root in build_roots {
        walker.walk_root_file(build_root)?;
    }
    assert!(walker.visiting.is_empty());
    assert!(walker.records.len() <= MAX_SOURCE_RECORDS);
    Ok(walker.records)
}

impl<'a> DerivationFileSourceWalker<'a> {
    fn new(import_paths: &'a [OsString], store_prefix: &'a str) -> Self {
        assert!(store_prefix.starts_with('/'));
        const { assert!(DERIVATION_FILE_COUNT_MAX > 1) };
        Self {
            import_paths,
            store_prefix,
            records: Vec::new(),
            visiting: BTreeSet::new(),
            completed_outputs: BTreeMap::new(),
            visited_derivation_count: 0,
            resolved_file_count: 0,
        }
    }

    fn walk_root_file(&mut self, root_file: &Path) -> Result<(), RunError> {
        let canonical_root = root_file.canonicalize().map_err(|error| {
            RunError::Internal(format!("canonicalizing source-bundle root {}: {error}", root_file.display()))
        })?;
        let root_dir = canonical_root
            .parent()
            .ok_or_else(|| {
                RunError::Internal(format!("source-bundle root has no parent: {}", canonical_root.display()))
            })?
            .to_path_buf();
        let roots = evaluate_build_root_with_import_paths(&canonical_root, self.import_paths)?;
        for (_, derivation) in roots {
            self.walk_derivation(&root_dir, &canonical_root, &derivation, 0)?;
        }
        assert!(canonical_root.starts_with(&root_dir));
        debug_assert!(self.visiting.is_empty());
        Ok(())
    }

    fn walk_derivation(
        &mut self,
        root_dir: &Path,
        owner_file: &Path,
        derivation: &crunch_glue::CrunchDerivation,
        depth: u32,
    ) -> Result<(), RunError> {
        self.require_depth_and_node_capacity(depth)?;
        if let Some(record) = fixed_fetcher_source_record(derivation)? {
            push_bounded_source_record(&mut self.records, record)?;
        }
        for input in &derivation.inputs {
            self.walk_input(root_dir, owner_file, input, depth.saturating_add(1))?;
        }
        assert!(self.visited_derivation_count <= MAX_DERIVED_SOURCE_WALK_NODES);
        debug_assert!(self.records.len() <= MAX_SOURCE_RECORDS);
        Ok(())
    }

    fn walk_input(
        &mut self,
        root_dir: &Path,
        owner_file: &Path,
        input: &crunch_glue::Input,
        depth: u32,
    ) -> Result<(), RunError> {
        match input {
            crunch_glue::Input::Source(source_path) => {
                let record = store_path_source_record(StorePathSourceRequest {
                    source_path,
                    store_prefix: self.store_prefix,
                })?;
                push_bounded_source_record(&mut self.records, record)
            }
            crunch_glue::Input::DerivationFile(reference) => {
                self.walk_derivation_file(root_dir, owner_file, reference, depth)
            }
            crunch_glue::Input::ResolvedDerivation(reference) => Err(RunError::Internal(format!(
                "source-bundle walk cannot recover sources from resolved derivation {}",
                reference.drv_path
            ))),
            crunch_glue::Input::OutputSelection(output) => {
                self.walk_derivation(root_dir, owner_file, &output.drv, depth)
            }
            crunch_glue::Input::PlanOutput(reference) => {
                self.walk_derivation(root_dir, owner_file, &reference.producer, depth)
            }
            crunch_glue::Input::Derivation(derivation) => self.walk_derivation(root_dir, owner_file, derivation, depth),
        }
    }

    fn walk_derivation_file(
        &mut self,
        root_dir: &Path,
        owner_file: &Path,
        reference: &crunch_glue::DerivationFileRef,
        depth: u32,
    ) -> Result<(), RunError> {
        self.require_file_capacity(depth)?;
        let path = resolve_source_derivation_file(root_dir, owner_file, &reference.path)?;
        if let Some(outputs) = self.completed_outputs.get(&path) {
            return validate_source_derivation_output(&path, reference.output.as_deref(), outputs);
        }
        if !self.visiting.insert(path.clone()) {
            return Err(RunError::Internal(format!(
                "source-bundle derivation-file cycle detected at {}",
                path.display()
            )));
        }
        self.resolved_file_count = self.resolved_file_count.saturating_add(1);
        let roots = evaluate_build_root_with_import_paths(&path, self.import_paths)?;
        if roots.len() != SINGLE_DERIVATION_FILE_ROOT_COUNT {
            return Err(RunError::Internal(format!(
                "source-bundle derivation-file {} must evaluate to exactly one root, observed {}",
                path.display(),
                roots.len()
            )));
        }
        let (_, derivation) = roots.into_iter().next().ok_or_else(|| {
            RunError::Internal(format!("source-bundle derivation-file {} returned no root", path.display()))
        })?;
        let outputs = derivation.outputs.iter().cloned().collect::<BTreeSet<_>>();
        validate_source_derivation_output(&path, reference.output.as_deref(), &outputs)?;
        let result = self.walk_derivation(root_dir, &path, &derivation, depth.saturating_add(1));
        let removed = self.visiting.remove(&path);
        assert!(removed, "visited source-bundle derivation file must be removed");
        result?;
        self.completed_outputs.insert(path, outputs);
        Ok(())
    }

    fn require_depth_and_node_capacity(&mut self, depth: u32) -> Result<(), RunError> {
        if depth > DERIVATION_FILE_DEPTH_MAX {
            return Err(RunError::Internal(format!(
                "source-bundle derivation depth exceeds {DERIVATION_FILE_DEPTH_MAX}"
            )));
        }
        self.visited_derivation_count = self
            .visited_derivation_count
            .checked_add(1)
            .ok_or_else(|| RunError::Internal("source-bundle derivation count overflow".to_string()))?;
        if self.visited_derivation_count > MAX_DERIVED_SOURCE_WALK_NODES {
            return Err(RunError::Internal(format!(
                "source-bundle derivation walk exceeds {MAX_DERIVED_SOURCE_WALK_NODES} nodes"
            )));
        }
        Ok(())
    }

    fn require_file_capacity(&self, depth: u32) -> Result<(), RunError> {
        if depth > DERIVATION_FILE_DEPTH_MAX || self.resolved_file_count >= DERIVATION_FILE_COUNT_MAX {
            return Err(RunError::Internal(format!(
                "source-bundle derivation-file bounds exceeded: depth={depth}, files={}",
                self.resolved_file_count
            )));
        }
        assert!(self.resolved_file_count < DERIVATION_FILE_COUNT_MAX);
        debug_assert!(depth <= DERIVATION_FILE_DEPTH_MAX);
        Ok(())
    }
}

fn validate_source_derivation_output(
    path: &Path,
    requested_output: Option<&str>,
    outputs: &BTreeSet<String>,
) -> Result<(), RunError> {
    if outputs.is_empty() {
        return Err(RunError::Internal(format!("source-bundle derivation-file {} has no outputs", path.display())));
    }
    if let Some(output) = requested_output
        && !outputs.contains(output)
    {
        return Err(RunError::Internal(format!(
            "source-bundle derivation-file {} does not declare requested output {output}",
            path.display()
        )));
    }
    assert!(!outputs.is_empty());
    debug_assert!(requested_output.is_none_or(|output| outputs.contains(output)));
    Ok(())
}

fn resolve_source_derivation_file(root_dir: &Path, owner_file: &Path, reference: &str) -> Result<PathBuf, RunError> {
    let reference_path = Path::new(reference);
    let normalized = reference_path.components().all(|component| matches!(component, Component::Normal(_)));
    let expected_extension =
        reference_path.extension().and_then(|extension| extension.to_str()) == Some(DERIVATION_FILE_EXTENSION);
    if reference.is_empty()
        || reference.len() > DERIVATION_FILE_PATH_BYTES_MAX
        || reference_path.is_absolute()
        || !normalized
        || !expected_extension
    {
        return Err(RunError::Internal(format!(
            "source-bundle derivation-file input must be a bounded normalized relative .ncl path: {reference}"
        )));
    }
    let owner_dir = owner_file.parent().ok_or_else(|| {
        RunError::Internal(format!("source-bundle derivation-file owner has no parent: {}", owner_file.display()))
    })?;
    let candidate = owner_dir.join(reference_path);
    let canonical = candidate.canonicalize().map_err(|error| {
        RunError::Internal(format!("resolving source-bundle derivation-file {}: {error}", candidate.display()))
    })?;
    if !canonical.starts_with(root_dir) || !canonical.is_file() {
        return Err(RunError::Internal(format!(
            "source-bundle derivation-file escapes its root or is not a file: {}",
            canonical.display()
        )));
    }
    assert!(canonical.starts_with(root_dir));
    debug_assert_eq!(canonical.extension().and_then(|extension| extension.to_str()), Some(DERIVATION_FILE_EXTENSION));
    Ok(canonical)
}

fn evaluate_build_root_with_import_paths(
    build_root: &Path,
    resolved_import_paths: &[OsString],
) -> Result<Vec<(String, crunch_glue::CrunchDerivation)>, RunError> {
    let mut session = crunch_eval::session::EvaluationSession::open_file(build_root, resolved_import_paths)
        .map_err(|err| RunError::Eval(format!("opening build root {}: {err}", build_root.display())))?;
    session
        .force_all_roots::<crunch_glue::CrunchDerivation>()
        .map_err(|err| RunError::Eval(format!("evaluating source bundle build root {}: {err}", build_root.display())))
}

fn print_bootstrap_profile_report(
    report: &BootstrapSourceBundleProfileReport,
    json_output: bool,
) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "format={} mode={} records={} manifest_blake3={} provider_kind={}",
        report.format,
        report.mode.as_str(),
        report.required_record_count,
        report.manifest_blake3,
        report.provider_kind
    );
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_mantle_source_refresh_report(report: &MantleSourceRefreshReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "format={} input_manifest_blake3={} output_manifest_blake3={} previous_mantle_source_blake3={} replacement_mantle_source_blake3={} preserved_records={} added_records={}",
        report.format,
        report.input_manifest_blake3,
        report.output_manifest_blake3,
        report.previous_mantle_source_blake3,
        report.replacement_mantle_source_blake3,
        report.preserved_record_count,
        report.added_record_count,
    );
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_self_build_hydration_report(report: &SelfBuildHydrationReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "format={} manifest_blake3={} vendor_blake3={} provider_archive_blake3={} imported={} existing={} pinned={}",
        report.format,
        report.manifest_blake3,
        report.vendor_content_blake3,
        report.provider_archive_content_blake3,
        report.imported_record_count,
        report.existing_record_count,
        report.pinned,
    );
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_plan_report(report: &SourceBundlePlanReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "format={} store_prefix={} records={} payload_bytes={} readiness={:?}",
        report.format, report.store_prefix, report.record_count, report.payload_bytes, report.ready_class
    );
    for record in &report.records {
        println!(
            "SOURCE_RECORD kind={:?} identity={} files={} payload_bytes={} blake3={}",
            record.kind, record.identity, record.file_count, record.payload_bytes, record.content_blake3
        );
    }
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_import_report(report: &SourceBundleImportReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    for record in &report.records {
        println!("SOURCE_IMPORT identity={} blake3={}", record.identity, record.content_blake3);
    }
    eprintln!(
        "imported={} skipped_present={} pinned={} manifest_blake3={}",
        report.imported_count, report.skipped_present_count, report.pinned, report.manifest_blake3
    );
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_verify_report(report: &SourceBundleVerifyReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "manifest_blake3={} readiness={:?} missing={} stale={} unsupported={} untrusted={}",
        report.manifest_blake3,
        report.ready_class,
        report.missing_records.len(),
        report.stale_records.len(),
        report.unsupported_records.len(),
        report.untrusted_records.len()
    );
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

pub fn print_offline_preflight_report(
    report: &SourceOfflinePreflightReport,
    is_json_output: bool,
) -> Result<(), RunError> {
    assert_eq!(report.format, SOURCE_OFFLINE_PREFLIGHT_FORMAT);
    assert_eq!(report.non_claim, SOURCE_BUNDLE_NON_CLAIM);
    if is_json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "format={} readiness={:?} records={} source_state_blake3={}",
        report.format, report.ready_class, report.record_count, report.source_state_blake3
    );
    if let Some(manifest_blake3) = &report.manifest_blake3 {
        println!("manifest_blake3={manifest_blake3}");
    }
    println!(
        "missing={} stale={} unsupported={} untrusted={} network_required={} unpinned={}",
        report.missing_records.len(),
        report.stale_records.len(),
        report.unsupported_records.len(),
        report.untrusted_records.len(),
        report.network_required_records.len(),
        report.unpinned_records.len()
    );
    for action in &report.next_actions {
        eprintln!(
            "next_action blocker_class={} command_hint={} description={}",
            action.blocker_class, action.command_hint, action.description
        );
    }
    for record in &report.records {
        println!(
            "SOURCE_PREFLIGHT_RECORD kind={:?} identity={} files={} payload_bytes={} blake3={}",
            record.kind, record.identity, record.file_count, record.payload_bytes, record.content_blake3
        );
    }
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fixture(root: &Path) {
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/main.txt"), b"hello").unwrap();
    }

    fn write_test_tar_archive(source: &Path, archive: &Path) {
        let file = fs::File::create(archive).unwrap();
        let mut builder = tar::Builder::new(file);
        builder.append_dir_all("source", source).unwrap();
        builder.finish().unwrap();
    }

    fn fixed_fetcher(name: &str, url: &str) -> crunch_glue::CrunchDerivation {
        let mut env = std::collections::HashMap::new();
        env.insert(FETCH_ENV_URL_KEY.to_string(), url.to_string());
        crunch_glue::CrunchDerivation {
            name: name.to_string(),
            builder: BUILTIN_FETCHURL_BUILDER.to_string(),
            system: "x86_64-linux".to_string(),
            args: Vec::new(),
            outputs: vec!["out".to_string()],
            dynamic_plan_outputs: Vec::new(),
            env,
            inputs: Vec::new(),
            fixed_output: Some(crunch_glue::FixedOutput {
                hash: "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_string(),
                algo: "sha256".to_string(),
                mode: "flat".to_string(),
            }),
            addressing_mode: "input-addressed".to_string(),
            provenance: None,
        }
    }

    fn fixed_fetcher_with_flat_blake3(name: &str, url: &str, content: &[u8]) -> crunch_glue::CrunchDerivation {
        let mut derivation = fixed_fetcher(name, url);
        let hash = NixHash::Blake3(*blake3::hash(content).as_bytes()).to_sri_string();
        derivation.fixed_output = Some(crunch_glue::FixedOutput {
            hash,
            algo: "blake3".to_string(),
            mode: "flat".to_string(),
        });
        derivation
    }

    fn root_derivation(inputs: Vec<crunch_glue::Input>) -> crunch_glue::CrunchDerivation {
        crunch_glue::CrunchDerivation {
            name: "root".to_string(),
            builder: "/bin/sh".to_string(),
            system: "x86_64-linux".to_string(),
            args: vec!["-c".to_string(), "true".to_string()],
            outputs: vec!["out".to_string()],
            dynamic_plan_outputs: Vec::new(),
            env: std::collections::HashMap::new(),
            inputs,
            fixed_output: None,
            addressing_mode: "input-addressed".to_string(),
            provenance: None,
        }
    }

    fn file_url(path: &Path) -> String {
        if path.is_dir() {
            return Url::from_directory_path(path).unwrap().to_string();
        }
        Url::from_file_path(path).unwrap().to_string()
    }

    fn materialized_record_from_payload(
        record: &SourceRecord,
        payload_path: &Path,
        skip_git_dir: bool,
    ) -> SourceRecord {
        let (files, payload_bytes) = if source_record_is_fetcher_input(record) {
            canonicalize_fetch_payload_entries(payload_path, skip_git_dir).unwrap()
        } else {
            canonicalize_payload_entries_with_policy(payload_path, skip_git_dir, false, None, false).unwrap()
        };
        let content_blake3 = digest_source_record_content(&record.kind, &record.metadata, &files).unwrap();
        SourceRecord {
            payload_bytes,
            content_blake3,
            files,
            ..record.clone()
        }
    }

    fn package_adapter(
        adapter: &str,
        lock_identity: &str,
        offline_control: &str,
        boundary: &str,
    ) -> SourceAdapterMetadata {
        let mut extra = BTreeMap::new();
        extra.insert("mirror-kind".to_string(), format!("{adapter}-mirror"));
        SourceAdapterMetadata {
            adapter: adapter.to_string(),
            lock_identity: lock_identity.to_string(),
            offline_control: offline_control.to_string(),
            generated_source_boundary: boundary.to_string(),
            extra,
        }
    }

    fn non_cargo_adapter() -> SourceAdapterMetadata {
        package_adapter("npm", "package-lock:demo", "npm-cache-offline", "no-generated-node-modules")
    }

    fn cargo_adapter() -> SourceAdapterMetadata {
        package_adapter("cargo", "Cargo.lock:demo", "cargo-net-offline", "vendor-deps-only")
    }

    fn adapter_with_extra(key: &str, value: &str) -> SourceAdapterMetadata {
        let mut adapter = cargo_adapter();
        adapter.extra.insert(key.to_string(), value.to_string());
        adapter
    }

    fn write_provider_manifest(path: &Path, provider_kind: &str) {
        let json = serde_json::json!({
            "schema_version": 1,
            "provider_kind": provider_kind,
            "reduction": {
                "retained_tools": ["cc", "ar"],
                "dropped_components": ["locale-catalogs"]
            },
            "normalized_seed_contract": {
                "target": "x86_64-linux-musl",
                "dynamic_linker": "ld-musl-x86_64.so.1"
            }
        });
        fs::write(path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
    }

    fn bootstrap_profile_fixture(temp: &Path) -> BootstrapSourceBundleProfileInput {
        let provider_archive = temp.join("provider-archive");
        let provider_manifest = temp.join("provider.json");
        let bootstrap_source = temp.join("bootstrap-src");
        let mantle_source = temp.join("mantle-src");
        let vendor_deps = temp.join("vendor-deps");
        let toolchain = temp.join("toolchain");
        let proof = temp.join("proof");
        write_fixture(&provider_archive);
        write_provider_manifest(&provider_manifest, BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED);
        write_fixture(&bootstrap_source);
        write_fixture(&mantle_source);
        write_fixture(&mantle_source.join(VENDOR_DEPS_DIR_NAME));
        fs::write(mantle_source.join("not-build-input.txt"), b"excluded").unwrap();
        write_fixture(&vendor_deps);
        write_fixture(&toolchain);
        write_fixture(&proof);
        BootstrapSourceBundleProfileInput {
            mode: BootstrapSourceBundleMode::SelfBuildProof,
            provider_archive,
            provider_manifest,
            bootstrap_sources: vec![bootstrap_source],
            stagex_source_bundle: None,
            mantle_source: Some(mantle_source),
            vendor_deps: Some(vendor_deps),
            toolchain_source_root: Some(toolchain),
            proof_inputs: vec![proof],
            supplemental_records: Vec::new(),
            lock_vendor: None,
        }
    }

    fn source_built_fixed_point_profile_fixture(temp: &Path) -> BootstrapSourceBundleProfileInput {
        let mut input = bootstrap_profile_fixture(temp);
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let payload = temp.join("native-fixed-payload.txt");
        fs::write(&payload, b"authenticated native source payload").unwrap();
        let fetcher = fixed_fetcher("native-fixed-src", &file_url(&payload));
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let planned =
            plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();
        let supplemental = materialized_record_from_payload(&planned.records[0], &payload, false);
        let native_source_manifest = assemble_source_bundle(vec![supplemental.clone()], "/mantle/store").unwrap();
        let native_source_manifest_path = temp.join("native-source-closure.json");
        write_source_bundle(&native_source_manifest_path, &native_source_manifest).unwrap();
        input.mode = BootstrapSourceBundleMode::SourceBuiltFixedPoint;
        input.provider_archive = repo.join("bootstrap/seeds/AMD64/hex0-seed");
        input.provider_manifest = repo.join("bootstrap/stagex-transition-lineage.json");
        input.bootstrap_sources = vec![native_source_manifest_path.clone()];
        input.stagex_source_bundle = Some(native_source_manifest_path);
        input.toolchain_source_root = None;
        input.supplemental_records = vec![supplemental];
        assert!(input.mantle_source.is_some());
        assert!(!input.proof_inputs.is_empty());
        input
    }

    fn cargo_sha256_hex(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(bytes))
    }

    fn write_hydration_checkout(checkout: &Path) {
        const PACKAGE_CHECKSUM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        fs::create_dir_all(checkout.join(".cargo")).unwrap();
        fs::write(
            checkout.join(".cargo/vendor-config.toml"),
            "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n[source.vendored-sources]\ndirectory = \"vendor-deps\"\n",
        )
        .unwrap();
        fs::write(
            checkout.join("Cargo.lock"),
            format!(
                "version = 4\n\n[[package]]\nname = \"dep-a\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{PACKAGE_CHECKSUM}\"\n"
            ),
        )
        .unwrap();
    }

    fn write_hydration_vendor(vendor: &Path, is_tampered: bool) {
        const PACKAGE_CHECKSUM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let package = vendor.join("dep-a");
        let manifest = b"[package]\nname = \"dep-a\"\nversion = \"0.1.0\"\n";
        let valid_lib = b"pub fn dep_a() {}\n";
        let materialized_lib = if is_tampered {
            b"pub fn tampered() {}\n".as_slice()
        } else {
            valid_lib.as_slice()
        };
        fs::create_dir_all(package.join("src")).unwrap();
        fs::write(package.join("Cargo.toml"), manifest).unwrap();
        fs::write(package.join("src/lib.rs"), materialized_lib).unwrap();
        let checksum = serde_json::json!({
            "files": {
                "Cargo.toml": cargo_sha256_hex(manifest),
                "src/lib.rs": cargo_sha256_hex(valid_lib),
            },
            "package": PACKAGE_CHECKSUM,
        });
        fs::write(package.join(".cargo-checksum.json"), serde_json::to_vec(&checksum).unwrap()).unwrap();
    }

    fn hydration_fixture(temp: &Path, is_vendor_tampered: bool) -> (SourceBundleManifest, PathBuf) {
        let input = bootstrap_profile_fixture(&temp.join("profile"));
        let vendor = input.vendor_deps.as_ref().unwrap();
        fs::remove_dir_all(vendor).unwrap();
        write_hydration_vendor(vendor, is_vendor_tampered);
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let checkout = temp.join("fresh-clone");
        write_hydration_checkout(&checkout);
        (manifest, checkout)
    }

    fn source_built_hydration_fixture(temp: &Path) -> (SourceBundleManifest, PathBuf) {
        let input = source_built_fixed_point_profile_fixture(&temp.join("profile"));
        let vendor = input.vendor_deps.as_ref().unwrap();
        fs::remove_dir_all(vendor).unwrap();
        write_hydration_vendor(vendor, false);
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let checkout = temp.join("source-built-fresh-clone");
        write_hydration_checkout(&checkout);
        assert!(manifest.records.len() > REQUIRED_HYDRATION_RECORD_CLASS_COUNT);
        assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
        (manifest, checkout)
    }
    const LOCK_VENDOR_TEST_PARENT: &str = "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-lock-vendor-plan.drv";
    const LOCK_VENDOR_TEST_PLAN_DIGEST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    fn lock_vendor_hydration_fixture(temp: &Path) -> (SourceBundleManifest, PathBuf, PathBuf, PathBuf) {
        let mut input = bootstrap_profile_fixture(&temp.join("profile"));
        input.mode = BootstrapSourceBundleMode::FreshCloneLockVendorInputs;
        input.bootstrap_sources.clear();
        input.vendor_deps = None;
        let source = input.mantle_source.as_ref().unwrap();
        write_hydration_checkout(source);
        let excluded = source.join(VENDOR_DEPS_DIR_NAME);
        fs::remove_dir_all(&excluded).unwrap();
        write_hydration_vendor(&excluded, false);
        let table = temp.join("selected-hashes-v1");
        fs::write(&table, "mantle-shared-lock-hashes-v1\n").unwrap();
        let producer = temp.join("lock-vendor-producer");
        fs::write(&producer, b"selected lock-vendor producer identity").unwrap();
        let output = temp.join(format!("{}-lock-vendor-inputs", "a".repeat(32)));
        write_hydration_vendor(&output, false);
        input.lock_vendor = Some(LockVendorProfileInputs {
            producer,
            selected_table: table,
            output: output.clone(),
            parent_drv_path: LOCK_VENDOR_TEST_PARENT.to_string(),
            canonical_plan_digest: LOCK_VENDOR_TEST_PLAN_DIGEST.to_string(),
            excluded_vendor: excluded,
        });
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let checkout = temp.join("fresh-checkout");
        write_hydration_checkout(&checkout);
        (manifest, checkout, output, source.to_path_buf())
    }

    #[test]
    fn lock_vendor_profile_omits_vendor_bytes_and_hydrates_fresh_checkout_with_verified_packages() {
        let temp = tempfile::tempdir().unwrap();
        let (manifest, checkout, output, source) = lock_vendor_hydration_fixture(temp.path());
        let report =
            bootstrap_source_bundle_profile_report(&manifest, BootstrapSourceBundleMode::FreshCloneLockVendorInputs)
                .unwrap();
        let receipt = lock_vendor_acquisition_record(&manifest).unwrap();
        let source_record = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap();
        let initial = manifest.manifest_blake3.clone();

        fs::create_dir_all(source.join("bootstrap/pins")).unwrap();
        fs::write(
            source.join("bootstrap/pins/cargo-shared-lock-hashes-v1"),
            concat!(
                "mantle-shared-lock-hashes-v1\n",
                "cargo/artifact-auth-core@0.1.0/git+ssh://git@github.com/OnixResearch/onix-artifact.git?rev=c932138d880ddf4c2967f4c024b489b5c0022bf1#c932138d880ddf4c2967f4c024b489b5c0022bf1\trecursive-sha256\t5c640b1bad0335e63d15461c3a69fa71f627842209cf2a9ff955bdca87c36055\thttps://github.com/OnixResearch/onix-artifact.git\n",
            ),
        )
        .unwrap();
        let mut input = bootstrap_profile_fixture(&temp.path().join("second-profile"));
        input.mode = BootstrapSourceBundleMode::FreshCloneLockVendorInputs;
        input.bootstrap_sources.clear();
        input.vendor_deps = None;
        input.mantle_source = Some(source.clone());
        input.lock_vendor = Some(LockVendorProfileInputs {
            producer: temp.path().join("lock-vendor-producer"),
            selected_table: temp.path().join("selected-hashes-v1"),
            output: output.clone(),
            parent_drv_path: LOCK_VENDOR_TEST_PARENT.to_string(),
            canonical_plan_digest: LOCK_VENDOR_TEST_PLAN_DIGEST.to_string(),
            excluded_vendor: source.join(VENDOR_DEPS_DIR_NAME),
        });
        // The reviewed B row changes the mutable full table, not the selected
        // producer input or source snapshot of the locked A package.
        let with_unrelated_row = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let unchanged_source =
            require_single_profile_record(&with_unrelated_row, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap();
        assert_eq!(source_record.content_blake3, unchanged_source.content_blake3);
        assert_eq!(receipt.content_blake3, lock_vendor_acquisition_record(&with_unrelated_row).unwrap().content_blake3);
        assert_eq!(initial, with_unrelated_row.manifest_blake3);
        assert!(receipt.files.is_empty());
        assert_eq!(receipt.payload_bytes, 0);
        assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
        let state = temp.path().join("state");
        let hydrated = hydrate_lock_vendor_source_bundle(
            &manifest,
            &initial,
            &checkout,
            &state,
            &output,
            LOCK_VENDOR_TEST_PARENT,
            LOCK_VENDOR_TEST_PLAN_DIGEST,
        )
        .unwrap();
        assert_eq!(hydrated.vendor_content_blake3, receipt.metadata[LOCK_VENDOR_OUTPUT_CONTENT_KEY]);
        assert_eq!(
            observed_hydrated_vendor_bytes(&manifest, &checkout).unwrap(),
            report.excluded_vendor_payload_bytes.unwrap()
        );
        assert_eq!(observed_imported_source_state(&manifest, &state, true).unwrap(), manifest.records.len() as u32);
        fs::write(checkout.join(VENDOR_DEPS_DIR_NAME).join("dep-a/src/lib.rs"), b"pub fn tampered() {}\n").unwrap();
        assert!(observed_hydrated_vendor_bytes(&manifest, &checkout).is_err());
    }

    #[test]
    fn lock_vendor_hydration_rejects_output_or_checkout_lock_mismatch_before_publication() {
        let temp = tempfile::tempdir().unwrap();
        let (manifest, checkout, output, _) = lock_vendor_hydration_fixture(temp.path());
        let state = temp.path().join("state");
        fs::write(output.join("dep-a/src/lib.rs"), b"pub fn tampered() {}\n").unwrap();
        assert!(
            hydrate_lock_vendor_source_bundle(
                &manifest,
                &manifest.manifest_blake3,
                &checkout,
                &state,
                &output,
                LOCK_VENDOR_TEST_PARENT,
                LOCK_VENDOR_TEST_PLAN_DIGEST,
            )
            .is_err()
        );
        assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
        assert!(!source_pins_dir(&state).exists());
        write_hydration_vendor(&output, false);
        fs::OpenOptions::new()
            .append(true)
            .open(checkout.join("Cargo.lock"))
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        assert!(
            hydrate_lock_vendor_source_bundle(
                &manifest,
                &manifest.manifest_blake3,
                &checkout,
                &state,
                &output,
                LOCK_VENDOR_TEST_PARENT,
                LOCK_VENDOR_TEST_PLAN_DIGEST,
            )
            .is_err()
        );
        assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
        assert!(!source_pins_dir(&state).exists());
    }

    #[test]
    fn lock_vendor_parent_identity_is_required_and_checked_before_hydration_publication() {
        let temp = tempfile::tempdir().unwrap();
        let (manifest, checkout, output, _) = lock_vendor_hydration_fixture(temp.path());
        let state = temp.path().join("state");
        for (parent, digest) in [
            ("/mantle/store/cccccccccccccccccccccccccccccccc-other.drv", LOCK_VENDOR_TEST_PLAN_DIGEST),
            (LOCK_VENDOR_TEST_PARENT, "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"),
            ("/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-not-a-derivation", LOCK_VENDOR_TEST_PLAN_DIGEST),
            (LOCK_VENDOR_TEST_PARENT, "not-a-blake3-digest"),
        ] {
            let error = hydrate_lock_vendor_source_bundle(
                &manifest,
                &manifest.manifest_blake3,
                &checkout,
                &state,
                &output,
                parent,
                digest,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("lock-vendor"), "{error}");
            assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
            assert!(!source_pins_dir(&state).exists());
        }
        let mut incomplete = manifest.clone();
        let receipt = incomplete
            .records
            .iter_mut()
            .find(|record| record.identity == BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION)
            .unwrap();
        receipt.metadata.remove(LOCK_VENDOR_PLAN_DIGEST_KEY);
        assert!(lock_vendor_acquisition_record(&incomplete).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn foreign_source_bundle_preserves_directory_links_and_modes_and_rejects_mode_tamper() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::symlink;

        const PAYLOAD_ID: &str = "foreign-tree";
        const STORE_PREFIX: &str = "/mantle/store";
        const FOREIGN_PATH: &str = "/nix/store/00000000000000000000000000000000-foreign-tree";
        const TARGET_PATH: &str = "/mantle/store/00000000000000000000000000000000-foreign-tree";
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("bin")).unwrap();
        fs::write(source.join("bin/tool"), b"tool").unwrap();
        fs::set_permissions(source.join("bin/tool"), fs::Permissions::from_mode(UNIX_EXECUTABLE_FILE_MODE)).unwrap();
        symlink("bin/tool", source.join("tool-link")).unwrap();
        let expected_content_blake3 = digest_bound_foreign_source_path(PAYLOAD_ID, &source).unwrap();
        let requirements = [crate::foreign_graph_compiler::CompiledSourceRequirement {
            payload_id: PAYLOAD_ID.to_string(),
            foreign_path: FOREIGN_PATH.to_string(),
            target_path: TARGET_PATH.to_string(),
            descriptor_digest: blake3::hash(b"foreign-tree-descriptor").to_hex().to_string(),
            expected_content_blake3: Some(expected_content_blake3),
        }];
        let bindings = [ForeignSourcePathBinding {
            payload_id: PAYLOAD_ID.to_string(),
            path: source.clone(),
        }];

        let manifest = plan_bound_foreign_source_bundle(&requirements, &bindings, STORE_PREFIX).unwrap();
        let record = manifest.records.first().unwrap();
        assert!(record.files.iter().any(|file| file.path == "bin/tool" && file.executable));
        assert!(record.files.iter().any(|file| {
            file.path == "tool-link"
                && file.file_type == SourceFileType::Symlink
                && file.symlink_target.as_deref() == Some("bin/tool")
        }));
        let materialized = temp.path().join("materialized");
        materialize_source_record_exact_payload(record, &materialized).unwrap();
        assert_eq!(fs::read(materialized.join("bin/tool")).unwrap(), b"tool");
        assert_eq!(fs::read_link(materialized.join("tool-link")).unwrap(), PathBuf::from("bin/tool"));

        fs::write(source.join("bin/tool"), b"tampered tool").unwrap();
        let producer_binding_error =
            plan_bound_foreign_source_bundle(&requirements, &bindings, STORE_PREFIX).unwrap_err();
        assert!(producer_binding_error.to_string().contains("does not match the producer binding"));

        let mut tampered = record.clone();
        tampered.files.iter_mut().find(|file| file.path == "bin/tool").unwrap().executable = false;
        let error = materialize_source_record_exact_payload(&tampered, &temp.path().join("rejected")).unwrap_err();
        assert!(error.to_string().contains("content digest mismatch"));
    }

    #[test]
    fn explicit_empty_source_bundle_is_digest_bound_and_rejects_structure_tamper() {
        let manifest = plan_empty_source_bundle("/nix/store").unwrap();
        validate_empty_source_bundle(&manifest).unwrap();
        assert!(manifest.records.is_empty());
        assert!(manifest.roots.is_empty());

        let mut tampered = manifest;
        tampered.store_prefix = "relative/store".to_string();
        tampered.manifest_blake3 = digest_manifest_without_digest(&tampered).unwrap();
        assert!(validate_empty_source_bundle(&tampered).is_err());
    }

    #[test]
    fn source_bundle_canonicalizes_equivalent_traversal() {
        let temp = tempfile::tempdir().unwrap();
        write_fixture(temp.path());
        let spec = SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "fixture".to_string(),
            path: temp.path().to_path_buf(),
            adapter: None,
        };
        let first = plan_source_bundle(std::slice::from_ref(&spec), "/mantle/store").unwrap();
        let second = plan_source_bundle(&[spec], "/mantle/store").unwrap();
        assert_eq!(first.manifest_blake3, second.manifest_blake3);
        assert_eq!(first.records[0].files[0].path, "src/main.txt");
    }

    #[test]
    fn source_relative_path_accepts_double_dot_inside_safe_cargo_fixture_name() {
        let path = "json_scanner/tests/inputs/n_number_-1.0..json";

        validate_source_relative_path_text(path).unwrap();

        assert!(path.contains(".."));
        assert!(!path.split('/').any(|component| component == ".."));
    }

    #[test]
    fn source_relative_path_rejects_parent_and_empty_components() {
        let parent = validate_source_relative_path_text("package/../outside").unwrap_err();
        let empty = validate_source_relative_path_text("package//file").unwrap_err();

        assert!(parent.to_string().contains("unsafe source relative path"));
        assert!(empty.to_string().contains("unsafe source relative path"));
    }

    #[test]
    fn source_bundle_accepts_single_file_payload_root() {
        let temp = tempfile::tempdir().unwrap();
        let source_file = temp.path().join("payload.txt");
        fs::write(&source_file, b"payload").unwrap();
        let spec = SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "fixture-file".to_string(),
            path: source_file,
            adapter: None,
        };
        let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();

        assert_eq!(manifest.records[0].files.len(), 1);
        assert_eq!(manifest.records[0].files[0].path, "payload.txt");
        assert_eq!(manifest.records[0].payload_bytes, 7);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn source_bundle_allows_case_sensitive_kernel_headers_only_for_bootstrap_archives() {
        let temp = tempfile::tempdir().unwrap();
        let headers = temp.path().join("headers");
        fs::create_dir_all(&headers).unwrap();
        fs::write(headers.join("xt_MARK.h"), b"upper\n").unwrap();
        fs::write(headers.join("xt_mark.h"), b"lower\n").unwrap();
        let bootstrap_spec = SourceSpec {
            kind: SourceRecordKind::BootstrapArchive,
            identity: "legacy-provider-headers".to_string(),
            path: headers.clone(),
            adapter: None,
        };
        let portable_spec = SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "portable-input".to_string(),
            path: headers,
            adapter: None,
        };

        let manifest = plan_source_bundle(&[bootstrap_spec], "/mantle/store").unwrap();
        let error = plan_source_bundle(&[portable_spec], "/mantle/store").unwrap_err();

        assert_eq!(manifest.records[0].files.len(), 2);
        assert!(error.to_string().contains("path case collision"));
    }

    #[test]
    fn exact_legacy_provider_fetch_is_a_case_sensitive_override_input() {
        let mut derivation = fixed_fetcher("legacy-provider", crate::bootstrap_source_root::LEGACY_MUSL_CC_URL);
        derivation.env.insert(FETCH_ENV_UNPACK_KEY.to_string(), "1".to_string());
        derivation.fixed_output = Some(crunch_glue::FixedOutput {
            hash: crate::bootstrap_source_root::LEGACY_MUSL_CC_HASH.to_string(),
            algo: "sha256".to_string(),
            mode: "recursive".to_string(),
        });

        let record = fixed_fetcher_source_record(&derivation).unwrap().unwrap();
        let mut wrong_hash_record = record.clone();
        wrong_hash_record.metadata.insert(RECORD_METADATA_HASH_KEY.to_string(), "sha256-wrong".to_string());

        assert_eq!(record.kind, SourceRecordKind::BootstrapArchive);
        assert!(source_record_is_fetcher_input(&record));
        assert_eq!(source_fetch_override_kind(&record).unwrap(), crunch_build::FetchSourceOverrideKind::Tarball);
        assert!(!source_record_is_legacy_provider_fetch(&wrong_hash_record));
        assert!(source_fetch_override_kind(&wrong_hash_record).is_err());
    }

    #[test]
    fn streaming_manifest_digest_matches_canonical_compact_json() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload");
        fs::write(&payload, b"digest fixture").unwrap();
        let manifest = plan_source_bundle(
            &[SourceSpec {
                kind: SourceRecordKind::LocalPath,
                identity: "digest-fixture".to_string(),
                path: payload,
                adapter: None,
            }],
            "/mantle/store",
        )
        .unwrap();
        let mut legacy_view = manifest.clone();
        legacy_view.manifest_blake3.clear();
        let expected = blake3::hash(&serde_json::to_vec(&legacy_view).unwrap()).to_hex().to_string();

        assert_eq!(digest_manifest_without_digest(&manifest).unwrap(), expected);
        assert_eq!(manifest.manifest_blake3, expected);
    }

    #[test]
    fn source_bundle_accepts_bounded_legacy_provider_compiler_payload() {
        const LEGACY_PROVIDER_COMPILER_BYTES: u64 = 16_777_217;
        let temp = tempfile::tempdir().unwrap();
        let compiler = temp.path().join("cc1plus");
        fs::File::create(&compiler).unwrap().set_len(LEGACY_PROVIDER_COMPILER_BYTES).unwrap();
        let spec = SourceSpec {
            kind: SourceRecordKind::BootstrapArchive,
            identity: "legacy-provider-compiler".to_string(),
            path: compiler,
            adapter: None,
        };

        let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();

        assert_eq!(manifest.records[0].payload_bytes, LEGACY_PROVIDER_COMPILER_BYTES);
        assert!(manifest.records[0].payload_bytes < MAX_SOURCE_FILE_BYTES);
    }

    #[test]
    fn source_bundle_rejects_payload_above_named_file_limit() {
        let temp = tempfile::tempdir().unwrap();
        let oversized = temp.path().join("oversized");
        fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_SOURCE_FILE_BYTES.checked_add(1).unwrap())
            .unwrap();
        let spec = SourceSpec {
            kind: SourceRecordKind::BootstrapArchive,
            identity: "oversized-provider-file".to_string(),
            path: oversized,
            adapter: None,
        };

        let error = plan_source_bundle(&[spec], "/mantle/store").unwrap_err();

        assert!(error.to_string().contains("limit"));
        assert!(error.to_string().contains(&MAX_SOURCE_FILE_BYTES.to_string()));
    }

    #[test]
    fn source_file_chunk_layout_is_bounded_exact_and_has_no_empty_tail() {
        const TEST_CHUNK_SIZE_BYTES_MAX: u64 = 8;
        const TEST_CHUNK_COUNT: u64 = 2;
        let exact_size_bytes = TEST_CHUNK_SIZE_BYTES_MAX.checked_mul(TEST_CHUNK_COUNT).unwrap();
        let partial_size_bytes = exact_size_bytes.checked_add(1).unwrap();

        let partial_tail = source_file_chunk_sizes(partial_size_bytes, TEST_CHUNK_SIZE_BYTES_MAX).unwrap();
        let exact_tail = source_file_chunk_sizes(exact_size_bytes, TEST_CHUNK_SIZE_BYTES_MAX).unwrap();

        assert_eq!(partial_tail, vec![TEST_CHUNK_SIZE_BYTES_MAX, TEST_CHUNK_SIZE_BYTES_MAX, 1]);
        assert_eq!(exact_tail, vec![TEST_CHUNK_SIZE_BYTES_MAX, TEST_CHUNK_SIZE_BYTES_MAX]);
        assert!(partial_tail.iter().all(|size| *size <= TEST_CHUNK_SIZE_BYTES_MAX));
        assert!(exact_tail.iter().all(|size| *size > 0));
    }

    #[test]
    fn materialization_recanonicalizes_only_declared_chunked_records_with_chunk_support() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload");
        fs::write(&payload, b"payload").unwrap();
        let spec = SourceSpec {
            kind: SourceRecordKind::ProofInput,
            identity: "chunk-policy-fixture".to_string(),
            path: payload,
            adapter: None,
        };
        let mut manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();

        assert!(!source_record_uses_canonical_chunks(&manifest.records[0]));
        manifest.records[0].files[0].chunk_index = Some(0);
        assert!(source_record_uses_canonical_chunks(&manifest.records[0]));
    }

    #[test]
    fn source_file_chunk_layout_rejects_zero_and_excessive_counts() {
        let error_zero_size = source_file_chunk_sizes(0, MAX_SOURCE_FILE_BYTES).unwrap_err();
        let error_zero_bound = source_file_chunk_sizes(1, 0).unwrap_err();
        let excessive_size = u64::try_from(MAX_SOURCE_FILES_PER_RECORD).unwrap().checked_add(1).unwrap();
        let error_excessive_count = source_file_chunk_sizes(excessive_size, 1).unwrap_err();

        assert!(error_zero_size.to_string().contains("positive inputs"));
        assert!(error_zero_bound.to_string().contains("positive inputs"));
        assert!(error_excessive_count.to_string().contains("chunk count exceeds"));
    }

    #[test]
    fn source_bundle_accepts_language_neutral_package_adapters() {
        let temp = tempfile::tempdir().unwrap();
        let cargo_root = temp.path().join("cargo");
        let npm_root = temp.path().join("npm");
        write_fixture(&cargo_root);
        write_fixture(&npm_root);
        let specs = [
            SourceSpec {
                kind: SourceRecordKind::PackageMirror,
                identity: "cargo-mirror".to_string(),
                path: cargo_root,
                adapter: Some(cargo_adapter()),
            },
            SourceSpec {
                kind: SourceRecordKind::PackageMirror,
                identity: "npm-mirror".to_string(),
                path: npm_root,
                adapter: Some(non_cargo_adapter()),
            },
        ];
        let manifest = plan_source_bundle(&specs, "/mantle/store").unwrap();
        let adapters = manifest
            .records
            .iter()
            .map(|record| record.adapter.as_ref().unwrap().adapter.as_str())
            .collect::<Vec<_>>();

        assert_eq!(manifest.records.len(), specs.len());
        assert_eq!(adapters, vec!["cargo", "npm"]);
        assert!(manifest.records.iter().all(|record| record.kind == SourceRecordKind::PackageMirror));
    }

    #[test]
    fn source_bundle_rejects_unsafe_identity() {
        let err = parse_source_spec("local-path:../bad:/tmp").unwrap_err();
        assert!(err.to_string().contains("unsafe source identity"));
    }

    #[test]
    fn source_bundle_rejects_incomplete_adapter_metadata() {
        let temp = tempfile::tempdir().unwrap();
        write_fixture(temp.path());
        let mut adapter = non_cargo_adapter();
        adapter.generated_source_boundary.clear();
        let spec = SourceSpec {
            kind: SourceRecordKind::PackageMirror,
            identity: "npm-mirror".to_string(),
            path: temp.path().to_path_buf(),
            adapter: Some(adapter),
        };

        let err = plan_source_bundle(&[spec], "/mantle/store").unwrap_err();
        assert!(err.to_string().contains("generated-source identity"));
    }

    #[test]
    fn source_bundle_rejects_malformed_roots_and_record_order() {
        let temp = tempfile::tempdir().unwrap();
        let first_root = temp.path().join("first");
        let second_root = temp.path().join("second");
        write_fixture(&first_root);
        write_fixture(&second_root);
        let specs = [
            SourceSpec {
                kind: SourceRecordKind::LocalPath,
                identity: "first".to_string(),
                path: first_root,
                adapter: None,
            },
            SourceSpec {
                kind: SourceRecordKind::LocalPath,
                identity: "second".to_string(),
                path: second_root,
                adapter: None,
            },
        ];
        let manifest = plan_source_bundle(&specs, "/mantle/store").unwrap();

        let mut bad_roots = manifest.clone();
        bad_roots.roots = vec!["second".to_string(), "first".to_string()];
        bad_roots.manifest_blake3 = digest_manifest_without_digest(&bad_roots).unwrap();
        let roots_err = validate_manifest(&bad_roots).unwrap_err();
        assert!(roots_err.to_string().contains("roots do not match"));

        let mut bad_order = manifest;
        bad_order.records.reverse();
        bad_order.roots = bad_order.records.iter().map(|record| record.identity.clone()).collect();
        bad_order.manifest_blake3 = digest_manifest_without_digest(&bad_order).unwrap();
        let order_err = validate_manifest(&bad_order).unwrap_err();
        assert!(order_err.to_string().contains("canonical order"));
    }

    fn single_file_manifest(temp: &tempfile::TempDir) -> SourceBundleManifest {
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, b"payload").unwrap();
        let spec = SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "fixture".to_string(),
            path: payload,
            adapter: None,
        };
        plan_source_bundle(&[spec], "/mantle/store").unwrap()
    }

    fn redigest_manifest(manifest: &mut SourceBundleManifest) {
        manifest.records[0].content_blake3 = digest_source_record_content(
            &manifest.records[0].kind,
            &manifest.records[0].metadata,
            &manifest.records[0].files,
        )
        .unwrap();
        manifest.manifest_blake3 = digest_manifest_without_digest(manifest).unwrap();
    }

    #[test]
    fn structure_only_validation_accepts_valid_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = single_file_manifest(&temp);
        validate_manifest_with_payload_mode(&manifest, ManifestPayloadValidation::StructureOnly).unwrap();
    }

    #[test]
    fn structure_only_validation_skips_payload_digest_but_full_mode_rejects_it() {
        let temp = tempfile::tempdir().unwrap();
        let mut tampered = single_file_manifest(&temp);
        tampered.records[0].files[0].content_hex = Some(HEXLOWER.encode(b"tamper"));
        tampered.records[0].files[0].size = 6;
        tampered.records[0].payload_bytes = 6;
        redigest_manifest(&mut tampered);

        validate_manifest_with_payload_mode(&tampered, ManifestPayloadValidation::StructureOnly).unwrap();
        let error =
            validate_manifest_with_payload_mode(&tampered, ManifestPayloadValidation::VerifyPayloads).unwrap_err();
        assert!(error.to_string().contains("digest mismatch"));
    }

    #[test]
    fn structure_only_validation_still_rejects_structural_violations() {
        let temp = tempfile::tempdir().unwrap();
        let mut bad = single_file_manifest(&temp);
        bad.records[0].files[0].symlink_target = Some("payload.txt".to_string());
        redigest_manifest(&mut bad);

        for mode in [
            ManifestPayloadValidation::StructureOnly,
            ManifestPayloadValidation::VerifyPayloads,
        ] {
            let error = validate_manifest_with_payload_mode(&bad, mode).unwrap_err();
            assert!(
                error.to_string().contains("carries a symlink target"),
                "mode {mode:?} must reject structural violation"
            );
        }
    }

    #[test]
    fn source_bundle_rejects_tampered_file_payload_and_store_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, b"payload").unwrap();
        let spec = SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "fixture".to_string(),
            path: payload,
            adapter: None,
        };
        let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();

        let tampered_payload = b"tamper";
        let tampered_payload_len = u64::try_from(tampered_payload.len()).unwrap();
        let mut bad_payload = manifest.clone();
        bad_payload.records[0].files[0].content_hex = Some(HEXLOWER.encode(tampered_payload));
        bad_payload.records[0].files[0].size = tampered_payload_len;
        bad_payload.records[0].payload_bytes = tampered_payload_len;
        bad_payload.records[0].content_blake3 = digest_source_record_content(
            &bad_payload.records[0].kind,
            &bad_payload.records[0].metadata,
            &bad_payload.records[0].files,
        )
        .unwrap();
        bad_payload.manifest_blake3 = digest_manifest_without_digest(&bad_payload).unwrap();
        let payload_err = validate_manifest(&bad_payload).unwrap_err();
        assert!(payload_err.to_string().contains("digest mismatch"));

        let provider_root = temp.path().join("provider");
        write_fixture(&provider_root);
        let provider_spec = SourceSpec {
            kind: SourceRecordKind::ProviderManifest,
            identity: "provider".to_string(),
            path: provider_root,
            adapter: None,
        };
        let mut bad_prefix = plan_source_bundle(&[provider_spec], "/mantle/store").unwrap();
        bad_prefix.records[0].store_prefix = Some("/nix/store".to_string());
        bad_prefix.manifest_blake3 = digest_manifest_without_digest(&bad_prefix).unwrap();
        let prefix_err = validate_manifest(&bad_prefix).unwrap_err();
        assert!(prefix_err.to_string().contains("store prefix mismatch"));
    }

    #[test]
    fn source_bundle_covers_bootstrap_provider_toolchain_and_proof_records() {
        let temp = tempfile::tempdir().unwrap();
        let bootstrap_root = temp.path().join("bootstrap");
        let proof_root = temp.path().join("proof");
        let provider_root = temp.path().join("provider");
        let toolchain_root = temp.path().join("toolchain");
        write_fixture(&bootstrap_root);
        write_fixture(&proof_root);
        write_fixture(&provider_root);
        write_fixture(&toolchain_root);
        let specs = [
            SourceSpec {
                kind: SourceRecordKind::BootstrapArchive,
                identity: "bootstrap".to_string(),
                path: bootstrap_root,
                adapter: None,
            },
            SourceSpec {
                kind: SourceRecordKind::ProofInput,
                identity: "proof".to_string(),
                path: proof_root,
                adapter: None,
            },
            SourceSpec {
                kind: SourceRecordKind::ProviderManifest,
                identity: "provider".to_string(),
                path: provider_root,
                adapter: None,
            },
            SourceSpec {
                kind: SourceRecordKind::ToolchainSourceRoot,
                identity: "toolchain".to_string(),
                path: toolchain_root,
                adapter: None,
            },
        ];
        let manifest = plan_source_bundle(&specs, "/mantle/store").unwrap();

        assert_eq!(manifest.records.len(), specs.len());
        assert_eq!(manifest.records[0].kind, SourceRecordKind::BootstrapArchive);
        assert_eq!(manifest.records[1].kind, SourceRecordKind::ProofInput);
        assert_eq!(manifest.records[2].store_prefix.as_deref(), Some("/mantle/store"));
        assert_eq!(manifest.records[3].store_prefix.as_deref(), Some("/mantle/store"));
    }

    // r[verify bootstrap_inventory.offline_bootstrap_source_bundles]
    #[test]
    fn bootstrap_source_profile_exports_imports_and_preflights_ready() {
        let temp = tempfile::tempdir().unwrap();
        let input = bootstrap_profile_fixture(temp.path());
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let report = bootstrap_source_bundle_profile_report(&manifest, input.mode).unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&manifest, &state_dir, true).unwrap();

        let preflight = offline_preflight_for_manifest(&manifest, &state_dir, None).unwrap();

        assert_eq!(report.format, BOOTSTRAP_SOURCE_PROFILE_FORMAT);
        assert_eq!(report.mode, BootstrapSourceBundleMode::SelfBuildProof);
        assert_eq!(report.required_record_count, 7);
        assert_eq!(report.provider_kind, BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED);
        assert_eq!(report.non_claim, BOOTSTRAP_SOURCE_PROFILE_NON_CLAIM);
        assert_eq!(preflight.ready_class, SourceReadiness::Ready);
        assert_eq!(preflight.record_count, report.required_record_count);
        assert!(preflight.source_state_blake3.len() == BLAKE3_HEX_BYTES);
    }

    // r[verify bootstrap_inventory.fresh_clone_source_hydration]
    #[test]
    fn self_build_hydration_materializes_valid_vendor_and_pins_provider_state() {
        let temp = tempfile::tempdir().unwrap();
        let (manifest, checkout) = hydration_fixture(temp.path(), false);
        let state_dir = temp.path().join("state");

        let report =
            hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap();
        let provider =
            bootstrap_legacy_seed_fetch_override_plan(&state_dir, "https://example.invalid/provider.tgz").unwrap();

        assert_eq!(report.format, SELF_BUILD_HYDRATION_REPORT_FORMAT);
        assert_eq!(report.manifest_blake3, manifest.manifest_blake3);
        assert!(report.imported_record_count > 0);
        assert!(report.pinned);
        assert!(checkout.join(VENDOR_DEPS_DIR_NAME).is_dir());
        crate::self_build::require_checked_vendor_inputs(&checkout).unwrap();
        assert_eq!(provider.report.ready_class, SourceReadiness::Ready);
        assert_eq!(provider.overrides.len(), 1);
        assert!(provider.overrides[0].payload_path.join("src/main.txt").is_file());
    }

    #[test]
    fn hydration_readback_rejects_partial_vendor_and_missing_pin() {
        let temp = tempfile::tempdir().unwrap();
        let (manifest, checkout) = hydration_fixture(temp.path(), false);
        let state_dir = temp.path().join("state");
        hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap();
        let vendor_index = plan_self_build_hydration(&manifest, &manifest.manifest_blake3).unwrap().vendor_record_index;
        let expected_vendor_bytes = manifest.records[vendor_index].payload_bytes;
        assert_eq!(observed_hydrated_vendor_bytes(&manifest, &checkout).unwrap(), expected_vendor_bytes);
        assert_eq!(
            observed_imported_source_state(&manifest, &state_dir, true).unwrap(),
            u32::try_from(manifest.records.len()).unwrap()
        );
        fs::remove_file(checkout.join(VENDOR_DEPS_DIR_NAME).join("dep-a/src/lib.rs")).unwrap();
        assert!(observed_hydrated_vendor_bytes(&manifest, &checkout).is_err());
        let pin = source_pins_dir(&state_dir).join(format!("{}.json", manifest.manifest_blake3));
        fs::remove_file(pin).unwrap();
        assert!(observed_imported_source_state(&manifest, &state_dir, true).is_err());
    }

    // r[verify bootstrap_inventory.fresh_clone_source_hydration]
    #[test]
    fn self_build_hydration_rejects_wrong_manifest_identity_without_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let (manifest, checkout) = hydration_fixture(temp.path(), false);
        let state_dir = temp.path().join("state");
        let wrong_digest = "f".repeat(BLAKE3_HEX_BYTES);

        let error = hydrate_self_build_source_bundle(&manifest, &wrong_digest, &checkout, &state_dir).unwrap_err();

        assert!(error.to_string().contains("manifest BLAKE3 mismatch"));
        assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
        assert!(!state_dir.exists());
    }

    // r[verify bootstrap_inventory.fresh_clone_source_hydration]
    #[test]
    fn self_build_hydration_rejects_missing_vendor_record_without_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let (manifest, checkout) = hydration_fixture(temp.path(), false);
        let records = manifest
            .records
            .into_iter()
            .filter(|record| {
                record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                    != Some(BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)
            })
            .collect::<Vec<_>>();
        let incomplete = assemble_source_bundle(records, "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");

        let error = hydrate_self_build_source_bundle(&incomplete, &incomplete.manifest_blake3, &checkout, &state_dir)
            .unwrap_err();

        assert!(error.to_string().contains("exactly one vendored-cargo-inputs"));
        assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
        assert!(!state_dir.exists());
    }

    // r[verify bootstrap_inventory.source_built_mantle_fixed_point]
    #[test]
    fn source_built_fixed_point_hydration_pins_all_sources_and_publishes_only_vendor() {
        let temp = tempfile::tempdir().unwrap();
        let (manifest, checkout) = source_built_hydration_fixture(temp.path());
        let state_dir = temp.path().join("source-built-state");

        let report =
            hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap();
        let verification = verify_source_bundle_state(&manifest, &state_dir).unwrap();
        let observed_record_count = report.imported_record_count.saturating_add(report.existing_record_count);

        assert_eq!(verification.ready_class, SourceReadiness::Ready);
        assert_eq!(observed_record_count, u32::try_from(manifest.records.len()).unwrap());
        assert!(checkout.join(VENDOR_DEPS_DIR_NAME).is_dir());
        assert!(!checkout.join("native-provider").exists());
        assert!(!checkout.join("rust-provider").exists());
        assert!(!checkout.join("mantle-output").exists());
        assert!(report.pinned);
    }

    // r[verify bootstrap_inventory.fresh_clone_source_hydration]
    #[test]
    fn self_build_hydration_preserves_existing_vendor_without_importing_state() {
        let temp = tempfile::tempdir().unwrap();
        let (manifest, checkout) = hydration_fixture(temp.path(), false);
        let destination = checkout.join(VENDOR_DEPS_DIR_NAME);
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("sentinel"), b"preserve").unwrap();
        let state_dir = temp.path().join("state");

        let error =
            hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap_err();

        assert!(error.to_string().contains("refuses to replace"));
        assert_eq!(fs::read(destination.join("sentinel")).unwrap(), b"preserve");
        assert!(!state_dir.exists());
    }

    // r[verify bootstrap_inventory.fresh_clone_source_hydration]
    #[test]
    fn self_build_hydration_rejects_vendor_checksum_drift_before_publication() {
        let temp = tempfile::tempdir().unwrap();
        let (manifest, checkout) = hydration_fixture(temp.path(), true);
        let state_dir = temp.path().join("state");

        let error =
            hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap_err();

        assert!(error.to_string().contains("vendor file checksum mismatch"));
        assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
        assert!(!state_dir.exists());
    }

    // r[verify bootstrap_inventory.fresh_clone_source_hydration]
    #[test]
    fn self_build_hydration_rolls_back_vendor_when_state_persistence_fails() {
        let temp = tempfile::tempdir().unwrap();
        let (manifest, checkout) = hydration_fixture(temp.path(), false);
        let state_dir = temp.path().join("state-file");
        fs::write(&state_dir, b"not-a-directory").unwrap();

        hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap_err();

        assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
        assert_eq!(fs::read(&state_dir).unwrap(), b"not-a-directory");
    }

    #[test]
    fn bootstrap_source_profile_fetch_override_consumes_pinned_provider_archive() {
        let temp = tempfile::tempdir().unwrap();
        let input = bootstrap_profile_fixture(temp.path());
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&manifest, &state_dir, true).unwrap();

        let plan =
            bootstrap_legacy_seed_fetch_override_plan(&state_dir, "https://example.invalid/provider.tgz").unwrap();

        assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
        assert_eq!(plan.overrides.len(), 1);
        assert_eq!(plan.overrides[0].kind, crunch_build::FetchSourceOverrideKind::Tarball);
        assert_eq!(plan.overrides[0].url, "https://example.invalid/provider.tgz");
        assert!(plan.overrides[0].payload_path.join("src/main.txt").exists());
    }

    #[test]
    fn fresh_clone_source_profile_fetch_override_consumes_pinned_provider_archive() {
        let temp = tempfile::tempdir().unwrap();
        let mut input = bootstrap_profile_fixture(temp.path());
        input.mode = BootstrapSourceBundleMode::FreshCloneInputs;
        input.bootstrap_sources.clear();
        input.mantle_source = None;
        input.toolchain_source_root = None;
        input.proof_inputs.clear();
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&manifest, &state_dir, true).unwrap();

        let plan =
            bootstrap_legacy_seed_fetch_override_plan(&state_dir, "https://example.invalid/provider.tgz").unwrap();

        assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
        assert_eq!(plan.overrides.len(), 1);
        assert!(plan.overrides[0].payload_path.join("src/main.txt").exists());
    }

    #[test]
    fn bootstrap_fetch_override_scratch_lives_until_plan_drop() {
        let temp = tempfile::tempdir().unwrap();
        let input = bootstrap_profile_fixture(temp.path());
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&manifest, &state_dir, true).unwrap();
        let plan =
            bootstrap_legacy_seed_fetch_override_plan(&state_dir, "https://example.invalid/provider.tgz").unwrap();
        let payload_path = plan.overrides[0].payload_path.clone();
        let retained_overrides = plan.overrides.clone();

        assert!(payload_path.is_dir());
        assert_eq!(retained_overrides[0].payload_path, payload_path);
        drop(plan);
        assert!(!payload_path.exists());
    }

    #[test]
    fn bootstrap_source_profile_fetch_override_rejects_unpinned_provider_archive() {
        let temp = tempfile::tempdir().unwrap();
        let input = bootstrap_profile_fixture(temp.path());
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&manifest, &state_dir, false).unwrap();

        let err =
            bootstrap_legacy_seed_fetch_override_plan(&state_dir, "https://example.invalid/provider.tgz").unwrap_err();

        assert!(err.to_string().contains("unpinned bootstrap provider archive"));
    }

    #[test]
    fn fresh_clone_source_profile_requires_vendor_but_not_unrelated_proof_inputs() {
        let temp = tempfile::tempdir().unwrap();
        let mut input = bootstrap_profile_fixture(temp.path());
        input.mode = BootstrapSourceBundleMode::FreshCloneInputs;
        input.bootstrap_sources.clear();
        input.mantle_source = None;
        input.toolchain_source_root = None;
        input.proof_inputs.clear();

        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let report = bootstrap_source_bundle_profile_report(&manifest, input.mode).unwrap();

        assert_eq!(report.mode, BootstrapSourceBundleMode::FreshCloneInputs);
        assert_eq!(report.required_record_count, u32::try_from(REQUIRED_HYDRATION_RECORD_CLASS_COUNT).unwrap());
        assert!(manifest.records.iter().any(|record| {
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                == Some(BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)
        }));
    }

    #[test]
    fn fresh_clone_fixed_point_profile_adds_materialized_fetches_without_widening_three_record_profile() {
        let temp = tempfile::tempdir().unwrap();
        let mut base_input = bootstrap_profile_fixture(temp.path());
        base_input.mode = BootstrapSourceBundleMode::FreshCloneInputs;
        base_input.bootstrap_sources.clear();
        base_input.mantle_source = None;
        base_input.toolchain_source_root = None;
        base_input.proof_inputs.clear();
        let base_manifest = plan_bootstrap_source_bundle_profile(&base_input, "/mantle/store").unwrap();
        assert_eq!(base_manifest.records.len(), REQUIRED_HYDRATION_RECORD_CLASS_COUNT);

        let payload = temp.path().join("fixed-payload.txt");
        fs::write(&payload, b"fixed payload").unwrap();
        let fetcher = fixed_fetcher("fixed-src", &file_url(&payload));
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let planned =
            plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();
        let supplemental = materialized_record_from_payload(&planned.records[0], &payload, false);
        let mut fixed_point_input = base_input;
        fixed_point_input.mode = BootstrapSourceBundleMode::FreshCloneFixedPoint;
        fixed_point_input.supplemental_records = vec![supplemental.clone()];

        let fixed_point_manifest = plan_bootstrap_source_bundle_profile(&fixed_point_input, "/mantle/store").unwrap();

        assert_eq!(fixed_point_manifest.records.len(), REQUIRED_HYDRATION_RECORD_CLASS_COUNT + 1);
        assert!(fixed_point_manifest.records.contains(&supplemental));
        assert_eq!(base_manifest.records.len(), REQUIRED_HYDRATION_RECORD_CLASS_COUNT);
    }

    // r[verify bootstrap_inventory.source_built_mantle_fixed_point]
    #[test]
    fn source_built_fixed_point_profile_carries_sources_without_provider_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let input = source_built_fixed_point_profile_fixture(temp.path());

        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let report = bootstrap_source_bundle_profile_report(&manifest, input.mode).unwrap();
        let hydration = plan_self_build_hydration(&manifest, &manifest.manifest_blake3).unwrap();

        assert_eq!(report.mode, BootstrapSourceBundleMode::SourceBuiltFixedPoint);
        assert_eq!(report.provider_kind, BOOTSTRAP_PROVIDER_KIND_STAGEX_LINEAGE);
        assert!(manifest.records.iter().any(|record| {
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                == Some(BOOTSTRAP_PROFILE_CLASS_STAGEX_SEED)
        }));
        assert!(manifest.records.iter().any(|record| {
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                == Some(BOOTSTRAP_PROFILE_CLASS_STAGEX_LINEAGE)
        }));
        assert!(manifest.records.iter().any(|record| record.kind == SourceRecordKind::ProofInput));
        assert!(manifest.records.iter().any(|record| {
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                == Some(BOOTSTRAP_PROFILE_CLASS_BOOTSTRAP_SOURCE)
        }));
        let fixed_point_records = source_built_fixed_point_profile_records(&manifest).unwrap();
        assert_eq!(fixed_point_records.native_source_manifest.identity, "bootstrap-source-0001");
        let mantle_source_record = manifest
            .records
            .iter()
            .find(|record| {
                record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                    == Some(BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE)
            })
            .expect("Mantle source record");
        assert!(mantle_source_record.files.iter().all(|file| file.path.starts_with("src/")));
        assert!(!mantle_source_record.files.iter().any(|file| file.path.starts_with("vendor-deps/")));
        assert!(!mantle_source_record.files.iter().any(|file| file.path == "not-build-input.txt"));
        assert!(manifest.records.iter().any(|record| record.kind == SourceRecordKind::LocalPath));
        assert!(manifest.records.iter().any(|record| record.kind == SourceRecordKind::PackageMirror));
        assert_eq!(manifest.records[hydration.provider_archive_record_index].identity, "stagex-seed");
        assert_eq!(manifest.records[hydration.provider_manifest_record_index].identity, "stagex-lineage");
        assert!(!manifest.records.iter().any(|record| record.identity.contains("imported-provider")));
    }

    // r[verify bootstrap_inventory.source_built_mantle_fixed_point]
    #[test]
    fn source_built_mantle_source_refresh_preserves_every_other_record() {
        let temp = tempfile::tempdir().unwrap();
        let input = source_built_fixed_point_profile_fixture(temp.path());
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let original_records = manifest.records.clone();
        let original = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();
        let replacement_root = temp.path().join("replacement-mantle-source");
        write_fixture(&replacement_root);
        fs::write(replacement_root.join("src/main.txt"), b"refreshed Mantle source").unwrap();
        let replacement =
            source_built_mantle_source_record(&replacement_root, &original.identity, &manifest.store_prefix).unwrap();
        let supplemental_payload = temp.path().join("host-tool-source.tar");
        fs::write(&supplemental_payload, b"host tool source").unwrap();
        let supplemental_fetcher = fixed_fetcher("host-tool-source", &file_url(&supplemental_payload));
        let supplemental_root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(supplemental_fetcher))]);
        let supplemental_plan = plan_source_bundle_from_derivations(
            &[("host-tool-source".to_string(), supplemental_root)],
            &[],
            &manifest.store_prefix,
        )
        .unwrap();
        let supplemental =
            materialized_record_from_payload(&supplemental_plan.records[0], &supplemental_payload, false);

        let (refreshed, report) =
            plan_source_built_mantle_source_refresh(manifest, replacement.clone(), vec![supplemental.clone()]).unwrap();

        assert_ne!(report.input_manifest_blake3, report.output_manifest_blake3);
        assert_ne!(report.previous_mantle_source_blake3, report.replacement_mantle_source_blake3);
        assert_eq!(report.replacement_mantle_source_blake3, replacement.content_blake3);
        assert_eq!(report.preserved_record_count as usize, original_records.len() - 1);
        assert_eq!(report.added_record_count, 1);
        assert!(refreshed.records.contains(&supplemental));
        for record in original_records.iter().filter(|record| record.identity != original.identity) {
            assert!(refreshed.records.contains(record));
        }
        assert_eq!(
            require_single_profile_record(&refreshed, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE)
                .unwrap()
                .content_blake3,
            replacement.content_blake3
        );
    }

    // r[verify bootstrap_inventory.source_built_mantle_fixed_point]
    #[test]
    fn source_built_vendor_inputs_refresh_replaces_only_the_vendor_record() {
        let temp = tempfile::tempdir().unwrap();
        let input = source_built_fixed_point_profile_fixture(temp.path());
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let original_records = manifest.records.clone();
        let original = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS).unwrap().clone();
        assert_eq!(original.kind, SourceRecordKind::PackageMirror);
        let replacement_root = temp.path().join("replacement-vendor-inputs");
        fs::create_dir_all(replacement_root.join("redb-3.1.3")).unwrap();
        fs::write(replacement_root.join("redb-3.1.3/Cargo.toml"), "[package]\nname = \"redb\"\nversion = \"3.1.3\"\n")
            .unwrap();
        fs::create_dir_all(replacement_root.join("git-repositories/github.com/cachix/turso/core")).unwrap();
        fs::write(
            replacement_root.join("git-repositories/github.com/cachix/turso/core/Cargo.toml"),
            "[package]\nname = \"turso_core\"\nversion = \"0.8.0-pre.7\"\n",
        )
        .unwrap();
        let replacement = bootstrap_profile_record(BootstrapProfileRecordRequest {
            kind: SourceRecordKind::PackageMirror,
            identity: original.identity.clone(),
            path: &replacement_root,
            mode: BootstrapSourceBundleMode::SourceBuiltFixedPoint,
            class: BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS,
            provider_metadata: None,
            store_prefix: &manifest.store_prefix,
        })
        .unwrap();

        let (refreshed, report) =
            plan_source_built_vendor_inputs_refresh(manifest.clone(), replacement.clone(), Vec::new()).unwrap();

        assert_ne!(report.input_manifest_blake3, report.output_manifest_blake3);
        assert_eq!(report.replacement_mantle_source_blake3, replacement.content_blake3);
        assert_eq!(report.added_record_count, 0);
        assert_eq!(
            require_single_profile_record(&refreshed, BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)
                .unwrap()
                .content_blake3,
            replacement.content_blake3
        );
        for record in original_records.iter().filter(|record| record.identity != original.identity) {
            assert!(refreshed.records.contains(record));
        }
        // A Mantle source replacement cannot stand in for the vendor record.
        let mantle = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();
        assert!(plan_source_built_vendor_inputs_refresh(manifest, mantle, Vec::new()).is_err());
    }

    // r[verify bootstrap_inventory.source_built_mantle_fixed_point]
    #[test]
    fn source_built_mantle_source_refresh_rejects_missing_and_duplicate_authority() {
        let temp = tempfile::tempdir().unwrap();
        let input = source_built_fixed_point_profile_fixture(temp.path());
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let original = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();
        let mut missing_records = manifest.records.clone();
        missing_records.retain(|record| record.identity != original.identity);
        let missing = assemble_source_bundle(missing_records, &manifest.store_prefix).unwrap();

        let missing_error = plan_source_built_mantle_source_refresh(missing, original.clone(), Vec::new()).unwrap_err();

        assert!(missing_error.to_string().contains("missing record class mantle-source"));

        let mut duplicate_record = original.clone();
        duplicate_record.identity = "duplicate-mantle-source-tree".to_string();
        let mut duplicate_records = manifest.records.clone();
        duplicate_records.push(duplicate_record);
        let duplicate = assemble_source_bundle(duplicate_records, &manifest.store_prefix).unwrap();

        let duplicate_error = plan_source_built_mantle_source_refresh(duplicate, original, Vec::new()).unwrap_err();

        assert!(duplicate_error.to_string().contains("duplicate record class mantle-source"));
    }

    // r[verify bootstrap_inventory.source_built_mantle_fixed_point]
    #[test]
    fn source_built_mantle_source_refresh_rejects_wrong_profile_mode() {
        let temp = tempfile::tempdir().unwrap();
        let input = source_built_fixed_point_profile_fixture(temp.path());
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let replacement =
            require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();
        let mut records = manifest.records.clone();
        let classified = records
            .iter_mut()
            .find(|record| {
                record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                    == Some(BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)
            })
            .unwrap();
        classified.metadata.insert(
            RECORD_METADATA_PROFILE_MODE_KEY.to_string(),
            BootstrapSourceBundleMode::SelfBuildProof.as_str().to_string(),
        );
        classified.content_blake3 =
            digest_source_record_content(&classified.kind, &classified.metadata, &classified.files).unwrap();
        let wrong_mode = assemble_source_bundle(records, &manifest.store_prefix).unwrap();

        let error = plan_source_built_mantle_source_refresh(wrong_mode, replacement, Vec::new()).unwrap_err();

        assert!(error.to_string().contains("every classified record"));
        assert!(error.to_string().contains("source-built-fixed-point mode"));
    }

    // r[verify bootstrap_inventory.source_built_mantle_fixed_point]
    #[test]
    fn source_built_mantle_source_refresh_rejects_supplemental_authority_drift() {
        let temp = tempfile::tempdir().unwrap();
        let input = source_built_fixed_point_profile_fixture(temp.path());
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let replacement =
            require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();

        let classified_error =
            plan_source_built_mantle_source_refresh(manifest.clone(), replacement.clone(), vec![replacement.clone()])
                .unwrap_err();

        assert!(classified_error.to_string().contains("not unclassified fetch-source authority"));

        let mut conflict = manifest
            .records
            .iter()
            .find(|record| {
                !record.metadata.contains_key(RECORD_METADATA_PROFILE_CLASS_KEY)
                    && source_record_is_fetcher_input(record)
            })
            .unwrap()
            .clone();
        conflict.metadata.insert("conflict-probe".to_string(), "true".to_string());
        conflict.content_blake3 =
            digest_source_record_content(&conflict.kind, &conflict.metadata, &conflict.files).unwrap();

        let conflict_error =
            plan_source_built_mantle_source_refresh(manifest, replacement, vec![conflict]).unwrap_err();

        assert!(conflict_error.to_string().contains("conflicts with the verified profile"));
    }

    #[test]
    fn source_bundle_no_replace_publication_preserves_existing_destination() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = plan_empty_source_bundle("/mantle/store").unwrap();
        let published = temp.path().join("published.json");
        write_source_bundle_no_replace(&published, &manifest).unwrap();
        assert_eq!(read_source_bundle(&published).unwrap(), manifest);

        fs::write(&published, b"existing destination").unwrap();
        let error = write_source_bundle_no_replace(&published, &manifest).unwrap_err();

        assert!(error.to_string().contains("without replacement"));
        assert_eq!(fs::read(&published).unwrap(), b"existing destination");
        assert!(!published.with_extension(SOURCE_REFRESH_TEMP_FILE_EXTENSION).exists());
    }

    // r[verify bootstrap_inventory.source_built_mantle_fixed_point]
    #[test]
    fn source_built_fixed_point_profile_rejects_missing_native_manifest_authority() {
        let temp = tempfile::tempdir().unwrap();
        let mut input = source_built_fixed_point_profile_fixture(temp.path());
        input.bootstrap_sources.clear();

        let error = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

        assert!(error.to_string().contains("requires at least one bootstrap source archive"));
        assert!(!error.to_string().contains("supplemental"));
    }

    // r[verify bootstrap_inventory.source_built_mantle_fixed_point]
    #[test]
    fn source_built_fixed_point_profile_rejects_missing_native_source_closure() {
        let temp = tempfile::tempdir().unwrap();
        let mut input = source_built_fixed_point_profile_fixture(temp.path());
        input.supplemental_records.clear();

        let error = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

        assert!(error.to_string().contains("source-built-fixed-point"));
        assert!(error.to_string().contains("requires materialized --include-bundle"));
        assert!(!error.to_string().contains("provider output"));
    }

    #[test]
    fn supplemental_bundle_reader_keeps_fetches_and_excludes_constructed_store_authorities() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload");
        fs::write(&payload, b"source payload").unwrap();
        let fetcher = fixed_fetcher("native-fixed-src", &file_url(&payload));
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let planned =
            plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();
        let supplemental = materialized_record_from_payload(&planned.records[0], &payload, false);
        let constructed = store_path_source_record(StorePathSourceRequest {
            source_path: "/mantle/store/fresh-stagex-provider",
            store_prefix: "/mantle/store",
        })
        .unwrap();
        let manifest =
            assemble_source_bundle(vec![supplemental.clone(), constructed.clone()], "/mantle/store").unwrap();
        let bundle = temp.path().join("current-native-source.json");
        write_source_bundle(&bundle, &manifest).unwrap();

        let observed = read_supplemental_bundle_records(&[bundle]).unwrap();

        assert_eq!(observed, vec![supplemental]);
        assert!(!source_record_is_fetcher_input(&constructed));
        assert!(constructed.files.is_empty());
    }

    #[test]
    fn supplemental_bundle_merge_deduplicates_exact_records_and_rejects_conflicts() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload");
        fs::write(&payload, b"source payload").unwrap();
        let mut records = canonicalize_source_specs(
            &[SourceSpec {
                kind: SourceRecordKind::LocalPath,
                identity: "shared-source".to_string(),
                path: payload,
                adapter: None,
            }],
            "/mantle/store",
        )
        .unwrap();
        let record = records.pop().unwrap();

        let merged = merge_identical_source_records(vec![record.clone(), record.clone()]).unwrap();
        assert_eq!(merged, vec![record.clone()]);

        let mut conflict = record;
        conflict.content_blake3 = "f".repeat(conflict.content_blake3.len());
        let error = merge_identical_source_records(vec![merged[0].clone(), conflict]).unwrap_err();
        assert!(error.to_string().contains("conflicting records"));
        assert!(error.to_string().contains("shared-source"));
    }

    // r[verify bootstrap_inventory.source_built_mantle_fixed_point]
    #[test]
    fn source_built_fixed_point_profile_rejects_provider_manifest_substitution() {
        let temp = tempfile::tempdir().unwrap();
        let mut input = source_built_fixed_point_profile_fixture(temp.path());
        let provider_manifest = temp.path().join("substituted-provider.json");
        write_provider_manifest(&provider_manifest, BOOTSTRAP_PROVIDER_KIND_STAGEX_LINEAGE);
        input.provider_manifest = provider_manifest;

        let error = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

        assert!(error.to_string().contains("StageX lineage manifest"));
        assert!(error.to_string().contains("parsing"));
        assert!(!error.to_string().contains("accepted"));
    }

    #[test]
    fn full_proof_source_override_plan_uses_pinned_fixed_point_profile() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("fixed-payload.txt");
        fs::write(&payload, b"fixed payload").unwrap();
        let fetcher = fixed_fetcher("fixed-src", &file_url(&payload));
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let planned =
            plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();
        let supplemental = materialized_record_from_payload(&planned.records[0], &payload, false);
        let mut input = bootstrap_profile_fixture(temp.path());
        input.mode = BootstrapSourceBundleMode::FreshCloneFixedPoint;
        input.bootstrap_sources.clear();
        input.mantle_source = None;
        input.toolchain_source_root = None;
        input.proof_inputs.clear();
        input.supplemental_records = vec![supplemental];
        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&manifest, &state_dir, true).unwrap();

        let plan = full_proof_source_fetch_override_plan(&state_dir, &manifest.manifest_blake3).unwrap();

        assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
        assert_eq!(plan.report.source_state_blake3, plan.overrides[0].source_state_blake3);
        assert_eq!(plan.overrides.len(), 1);
        assert_eq!(fs::read(&plan.overrides[0].payload_path).unwrap(), b"fixed payload");
    }

    #[test]
    fn fresh_clone_fixed_point_profile_rejects_missing_materialized_fetch_closure() {
        let temp = tempfile::tempdir().unwrap();
        let mut input = bootstrap_profile_fixture(temp.path());
        input.mode = BootstrapSourceBundleMode::FreshCloneFixedPoint;
        input.bootstrap_sources.clear();
        input.mantle_source = None;
        input.toolchain_source_root = None;
        input.proof_inputs.clear();
        input.supplemental_records.clear();

        let error = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

        assert!(error.to_string().contains("requires materialized --include-bundle fetch records"));
        assert!(error.to_string().contains("fresh-clone-fixed-point"));
    }

    #[test]
    fn bootstrap_source_profile_rejects_missing_vendor_for_self_build() {
        let temp = tempfile::tempdir().unwrap();
        let mut input = bootstrap_profile_fixture(temp.path());
        input.vendor_deps = None;

        let err = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

        assert!(err.to_string().contains("requires --vendor-deps"));
    }

    #[test]
    fn fresh_clone_source_profile_accepts_runtime_generated_provider_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let mut input = bootstrap_profile_fixture(temp.path());
        input.mode = BootstrapSourceBundleMode::FreshCloneInputs;
        input.bootstrap_sources.clear();
        input.mantle_source = None;
        input.toolchain_source_root = None;
        input.proof_inputs.clear();
        let runtime_manifest = serde_json::json!({
            "provider_id": BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED,
            "target": "x86_64-linux-musl",
            "reduction": {
                "retained_tools": ["cc", "ar"],
                "dropped_components": ["locale-catalogs"]
            }
        });
        fs::write(&input.provider_manifest, serde_json::to_vec_pretty(&runtime_manifest).unwrap()).unwrap();

        let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let report = bootstrap_source_bundle_profile_report(&manifest, input.mode).unwrap();

        assert_eq!(report.provider_kind, BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED);
        assert_eq!(report.mode, BootstrapSourceBundleMode::FreshCloneInputs);
    }

    #[test]
    fn bootstrap_source_profile_rejects_wrong_provider_kind() {
        let temp = tempfile::tempdir().unwrap();
        let input = bootstrap_profile_fixture(temp.path());
        write_provider_manifest(&input.provider_manifest, BOOTSTRAP_PROVIDER_KIND_SOURCE_ROOT);

        let err = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

        assert!(err.to_string().contains("provider kind mismatch"));
    }

    #[test]
    fn bootstrap_source_profile_rejects_provider_manifest_without_reduction() {
        let temp = tempfile::tempdir().unwrap();
        let input = bootstrap_profile_fixture(temp.path());
        let bad = serde_json::json!({
            "schema_version": 1,
            "provider_kind": BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED,
            "normalized_seed_contract": { "target": "x86_64-linux-musl" }
        });
        fs::write(&input.provider_manifest, serde_json::to_string_pretty(&bad).unwrap()).unwrap();

        let err = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

        assert!(err.to_string().contains("reduced-provider provenance"));
    }

    #[test]
    fn source_bundle_derives_fetcher_and_store_path_inputs_from_build_root() {
        let fetcher = fixed_fetcher("crate-src", "https://static.example.invalid/crate.tar.gz");
        let store_path = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bash".to_string();
        let root = root_derivation(vec![
            crunch_glue::Input::Derivation(Box::new(fetcher.clone())),
            crunch_glue::Input::Derivation(Box::new(fetcher)),
            crunch_glue::Input::Source(store_path.clone()),
            crunch_glue::Input::Source(store_path.clone()),
        ]);
        let manifest =
            plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();

        assert_eq!(manifest.records.len(), 2);
        let fixed = manifest.records.iter().find(|record| record.kind == SourceRecordKind::FixedUrl).unwrap();
        assert_eq!(fixed.payload_bytes, 0);
        assert!(fixed.files.is_empty());
        assert_eq!(
            fixed.metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str),
            Some("https://static.example.invalid/crate.tar.gz")
        );
        assert_eq!(fixed.metadata.get(RECORD_METADATA_HASH_ALGO_KEY).map(String::as_str), Some("sha256"));

        let store =
            manifest.records.iter().find(|record| record.kind == SourceRecordKind::ToolchainSourceRoot).unwrap();
        assert_eq!(store.store_prefix.as_deref(), Some("/mantle/store"));
        assert_eq!(store.metadata.get(RECORD_METADATA_STORE_PATH_KEY), Some(&store_path));
        assert!(store.files.is_empty());
    }

    #[test]
    fn source_bundle_preserves_fetch_policy_metadata_from_fetch_derivation() {
        let mut fetcher = fixed_fetcher("crate-src", "https://static.example.invalid/crate.tar.gz");
        fetcher.env.insert(FETCH_ENV_FETCH_POLICY_KEY.to_string(), "build-fetch-action".to_string());
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let manifest =
            plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();
        let record = manifest.records.iter().find(|record| record.kind == SourceRecordKind::FixedUrl).unwrap();

        assert_eq!(record.metadata.get(FETCH_ENV_FETCH_POLICY_KEY).map(String::as_str), Some("build-fetch-action"));
        assert_eq!(
            record.metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str),
            Some("https://static.example.invalid/crate.tar.gz")
        );
    }

    #[test]
    fn source_bundle_derives_vcs_snapshot_from_git_fetcher() {
        let mut git = fixed_fetcher("repo-src", "https://example.invalid/repo.git");
        git.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
        git.env.insert(FETCH_ENV_REV_KEY.to_string(), "refs/tags/v1".to_string());
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(git))]);
        let manifest =
            plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();

        assert_eq!(manifest.records.len(), 1);
        let record = &manifest.records[0];
        assert_eq!(record.kind, SourceRecordKind::VcsSnapshot);
        assert_eq!(record.metadata.get(FETCH_ENV_REV_KEY).map(String::as_str), Some("refs/tags/v1"));
        assert_eq!(record.metadata.get(FETCH_ENV_TYPE_KEY).map(String::as_str), Some(FETCH_ENV_TYPE_GIT));
    }

    #[test]
    fn source_bundle_rejects_vcs_snapshot_without_revision_identity() {
        let mut git = fixed_fetcher("repo-src", "https://example.invalid/repo.git");
        git.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(git))]);

        let err =
            plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap_err();

        assert!(err.to_string().contains("missing env.rev"));
    }

    #[test]
    fn source_bundle_export_materializes_local_file_fetcher_payload() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, b"payload").unwrap();
        let fetcher = fixed_fetcher("file-src", &file_url(&payload));
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);

        let planned =
            plan_source_bundle_from_derivations(&[("default".to_string(), root.clone())], &[], "/mantle/store")
                .unwrap();
        let exported =
            export_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();

        assert!(planned.records[0].files.is_empty());
        assert_eq!(exported.records[0].kind, SourceRecordKind::FixedUrl);
        assert_eq!(exported.records[0].files.len(), 1);
        assert_eq!(exported.records[0].files[0].path, "payload.txt");
        assert_eq!(exported.records[0].payload_bytes, 7);
        assert_eq!(
            exported.records[0].metadata.get(RECORD_METADATA_URL_KEY),
            planned.records[0].metadata.get(RECORD_METADATA_URL_KEY)
        );
    }

    #[test]
    fn source_bundle_export_uses_imported_state_for_remote_fetcher_payload() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, b"payload").unwrap();
        let fetcher = fixed_fetcher("remote-src", "https://example.invalid/source.tar.gz");
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let roots = [("default".to_string(), root.clone())];
        let planned = plan_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
        let materialized = materialized_record_from_payload(&planned.records[0], &payload, false);
        let source_state_manifest = assemble_source_bundle(vec![materialized.clone()], "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&source_state_manifest, &state_dir, true).unwrap();

        let exported =
            export_source_bundle_from_derivations_with_state(&roots, &[], "/mantle/store", &state_dir).unwrap();

        assert_eq!(exported.records[0].files.len(), 1);
        assert_eq!(exported.records[0].files[0].path, "payload.txt");
        assert_eq!(exported.records[0].content_blake3, materialized.content_blake3);
        assert_eq!(exported.records[0].metadata, planned.records[0].metadata);
    }

    #[test]
    fn source_bundle_export_rejects_imported_remote_payload_with_wrong_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, b"payload").unwrap();
        let fetcher = fixed_fetcher("remote-src", "https://example.invalid/source.tar.gz");
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let roots = [("default".to_string(), root.clone())];
        let planned = plan_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
        let mut wrong = materialized_record_from_payload(&planned.records[0], &payload, false);
        wrong
            .metadata
            .insert(RECORD_METADATA_URL_KEY.to_string(), "https://example.invalid/other.tar.gz".to_string());
        wrong.content_blake3 = digest_source_record_content(&wrong.kind, &wrong.metadata, &wrong.files).unwrap();
        let source_state_manifest = assemble_source_bundle(vec![wrong], "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&source_state_manifest, &state_dir, true).unwrap();

        let err =
            export_source_bundle_from_derivations_with_state(&roots, &[], "/mantle/store", &state_dir).unwrap_err();

        assert!(err.to_string().contains("cannot materialize non-local source URL"));
    }

    #[test]
    fn source_bundle_export_materializes_local_vcs_snapshot_without_dot_git() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().join("checkout");
        let revision = "0123456789abcdef0123456789abcdef01234567";
        fs::create_dir_all(checkout.join("src")).unwrap();
        write_git_checkout_revision(&checkout, "refs/heads/main", revision);
        fs::write(checkout.join("src/main.txt"), b"hello").unwrap();
        fs::write(checkout.join(DOT_GIT_DIR_NAME).join("config"), b"secret").unwrap();
        let mut git = fixed_fetcher("repo-src", &file_url(&checkout));
        git.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
        git.env.insert(FETCH_ENV_REV_KEY.to_string(), "refs/heads/main".to_string());
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(git))]);

        let exported =
            export_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();

        assert_eq!(exported.records[0].kind, SourceRecordKind::VcsSnapshot);
        let paths = exported.records[0].files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>();
        assert_eq!(paths, vec!["src/main.txt"]);
        assert_eq!(exported.records[0].metadata.get(FETCH_ENV_REV_KEY).map(String::as_str), Some("refs/heads/main"));
    }

    #[test]
    fn source_bundle_export_rejects_local_vcs_revision_mismatch() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().join("checkout");
        let head_revision = "0123456789abcdef0123456789abcdef01234567";
        let requested_revision = "89abcdef0123456789abcdef0123456789abcdef";
        fs::create_dir_all(checkout.join("src")).unwrap();
        write_git_checkout_revision(&checkout, "refs/heads/main", head_revision);
        fs::write(checkout.join("src/main.txt"), b"hello").unwrap();
        let mut git = fixed_fetcher("repo-src", &file_url(&checkout));
        git.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
        git.env.insert(FETCH_ENV_REV_KEY.to_string(), requested_revision.to_string());
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(git))]);

        let err =
            export_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap_err();

        assert!(err.to_string().contains("checkout revision mismatch"));
    }

    fn write_git_checkout_revision(checkout: &Path, ref_name: &str, revision: &str) {
        let git_dir = checkout.join(DOT_GIT_DIR_NAME);
        let ref_path = git_dir.join(ref_name);
        fs::create_dir_all(ref_path.parent().unwrap()).unwrap();
        fs::write(git_dir.join(GIT_HEAD_REF), format!("{GIT_REF_PREFIX}{ref_name}\n")).unwrap();
        fs::write(ref_path, format!("{revision}\n")).unwrap();
    }

    #[test]
    fn source_bundle_export_rejects_remote_fetcher_without_local_payload() {
        let fetcher = fixed_fetcher("remote-src", "https://example.invalid/source.tar.gz");
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);

        let err =
            export_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap_err();
        assert!(err.to_string().contains("cannot materialize non-local source URL"));
    }

    #[test]
    fn source_bundle_rejects_unfixed_builtin_fetcher_in_build_root() {
        let mut fetcher = fixed_fetcher("bad-src", "https://example.invalid/bad.tar.gz");
        fetcher.fixed_output = None;
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);

        let err =
            plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap_err();
        assert!(err.to_string().contains("cannot be source-bundled without fixed_output"));
    }

    #[test]
    fn source_bundle_import_and_verify_are_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let source_root = temp.path().join("source");
        write_fixture(&source_root);
        let spec = SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "fixture".to_string(),
            path: source_root,
            adapter: None,
        };
        let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        let first = import_source_bundle(&manifest, &state_dir, true).unwrap();
        assert_eq!(first.imported_count, 1);
        assert!(first.pinned);
        let second = import_source_bundle(&manifest, &state_dir, true).unwrap();
        assert_eq!(second.imported_count, 0);
        assert_eq!(second.skipped_present_count, 1);
        let verify = verify_source_bundle_state(&manifest, &state_dir).unwrap();
        assert_eq!(verify.ready_class, SourceReadiness::Ready);
    }

    #[test]
    fn constructed_store_path_import_skips_only_identical_content() {
        let temp = tempfile::tempdir().unwrap();
        let physical_path = temp.path().join("constructed-provider");
        let state_dir = temp.path().join("state");
        fs::create_dir(&physical_path).unwrap();
        fs::write(physical_path.join("provider.txt"), b"verified-provider").unwrap();
        let logical_path = "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-constructed-provider";

        let first =
            import_constructed_store_path_source(logical_path, &physical_path, &state_dir, "/mantle/store").unwrap();
        let second =
            import_constructed_store_path_source(logical_path, &physical_path, &state_dir, "/mantle/store").unwrap();
        fs::write(physical_path.join("provider.txt"), b"substituted-provider").unwrap();
        let changed =
            import_constructed_store_path_source(logical_path, &physical_path, &state_dir, "/mantle/store").unwrap();

        assert_eq!(first.imported_count, 1);
        assert_eq!(first.skipped_present_count, 0);
        assert_eq!(second.imported_count, 0);
        assert_eq!(second.skipped_present_count, 1);
        assert_eq!(changed.imported_count, 1);
        assert_eq!(changed.skipped_present_count, 0);
        assert_ne!(first.records[0].content_blake3, changed.records[0].content_blake3);
    }

    #[test]
    fn source_bundle_verify_reports_missing_state() {
        let temp = tempfile::tempdir().unwrap();
        write_fixture(temp.path());
        let spec = SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "fixture".to_string(),
            path: temp.path().to_path_buf(),
            adapter: None,
        };
        let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();
        let verify = verify_source_bundle_state(&manifest, &temp.path().join("missing-state")).unwrap();
        assert_eq!(verify.ready_class, SourceReadiness::Missing);
        assert_eq!(verify.missing_records, vec!["fixture".to_string()]);
    }

    #[test]
    fn pinned_virtual_store_path_is_not_offline_ready() {
        let temp = tempfile::tempdir().unwrap();
        let logical = format!("/mantle/store/{}-fixture", "0".repeat(32));
        let root = root_derivation(vec![crunch_glue::Input::Source(logical.clone())]);
        let roots = [("default".to_string(), root)];
        let planned =
            assemble_source_bundle(collect_build_source_records(&roots, "/mantle/store").unwrap(), "/mantle/store")
                .unwrap();
        import_source_bundle(&planned, temp.path(), true).unwrap();

        let report = offline_preflight_for_derivations(&roots, temp.path(), "/mantle/store", None).unwrap();
        assert_eq!(report.ready_class, SourceReadiness::Missing);
        assert_eq!(report.missing_records, vec![planned.records[0].identity.clone()]);
    }

    #[test]
    fn forged_store_root_attestation_requires_physical_signer() {
        let temp = tempfile::tempdir().unwrap();
        let logical = format!("/mantle/store/{}-fixture", "0".repeat(32));
        let mut record = store_path_source_record(StorePathSourceRequest {
            source_path: &logical,
            store_prefix: "/mantle/store",
        })
        .unwrap();
        let attestation = StorePathAttestation {
            logical_store_path: logical.clone(),
            nar_sha256: "a".repeat(NAR_SHA256_HEX_BYTES),
            nar_size: 1,
            signed_fingerprint_blake3: "b".repeat(BLAKE3_HEX_BYTES),
        };
        record.content_blake3 =
            digest_attested_store_path_record(&record.kind, &record.metadata, &attestation).unwrap();
        record.store_path_attestation = Some(attestation);
        let signed_manifest = assemble_source_bundle(vec![record.clone()], "/mantle/store").unwrap();
        import_source_bundle(&signed_manifest, temp.path(), true).unwrap();
        let roots = [("default".to_string(), root_derivation(vec![crunch_glue::Input::Source(logical)]))];
        let without_keys = offline_preflight_for_derivations(&roots, temp.path(), "/mantle/store", None).unwrap();
        assert_eq!(without_keys.ready_class, SourceReadiness::Untrusted);
        assert_eq!(without_keys.untrusted_records, vec![record.identity.clone()]);

        let output_dir = temp.path().join("store");
        fs::create_dir(&output_dir).unwrap();
        let trust = SourceStoreTrust {
            output_dir: &output_dir,
            backend: crunch_store::StoreBackend::Snix,
            trusted_keys: &[],
        };
        let with_no_signer =
            offline_preflight_for_derivations(&roots, temp.path(), "/mantle/store", Some(&trust)).unwrap();
        assert_eq!(with_no_signer.ready_class, SourceReadiness::Untrusted);

        let mut wrong_path = record.clone();
        wrong_path.store_path_attestation.as_mut().unwrap().logical_store_path =
            format!("/mantle/store/{}-other", "0".repeat(32));
        wrong_path.content_blake3 = digest_attested_store_path_record(
            &wrong_path.kind,
            &wrong_path.metadata,
            wrong_path.store_path_attestation.as_ref().unwrap(),
        )
        .unwrap();
        assert!(validate_source_record(&wrong_path, ManifestPayloadValidation::VerifyPayloads).is_err());
    }

    #[test]
    fn source_offline_preflight_accepts_pinned_imported_file_payload() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, b"payload").unwrap();
        let fetcher = fixed_fetcher("file-src", &file_url(&payload));
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let roots = [("default".to_string(), root.clone())];
        let exported = export_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&exported, &state_dir, true).unwrap();

        let report = offline_preflight_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap();

        assert_eq!(report.ready_class, SourceReadiness::Ready);
        assert_eq!(report.record_count, 1);
        assert!(report.manifest_blake3.is_some());
        assert!(report.missing_records.is_empty());
        assert!(report.network_required_records.is_empty());
        assert!(report.unpinned_records.is_empty());
        assert!(report.next_actions.is_empty());
    }

    #[test]
    fn source_offline_preflight_reports_missing_local_source_state() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, b"payload").unwrap();
        let fetcher = fixed_fetcher("file-src", &file_url(&payload));
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);

        let report = offline_preflight_for_derivations(
            &[("default".to_string(), root)],
            &temp.path().join("missing-state"),
            "/mantle/store",
            None,
        )
        .unwrap();

        assert_eq!(report.ready_class, SourceReadiness::Missing);
        assert_eq!(report.missing_records.len(), 1);
        assert!(report.network_required_records.is_empty());
        assert_eq!(report.next_actions.len(), 1);
        assert_eq!(report.next_actions[0].blocker_class, "missing-source-state");
        assert_eq!(report.next_actions[0].command_hint, SOURCE_NEXT_ACTION_EXPORT_IMPORT_PIN);
    }

    #[test]
    fn source_offline_preflight_reports_remote_network_requirement() {
        let temp = tempfile::tempdir().unwrap();
        let fetcher = fixed_fetcher("remote-src", "https://example.invalid/source.tar.gz");
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);

        let report = offline_preflight_for_derivations(
            &[("default".to_string(), root)],
            &temp.path().join("state"),
            "/mantle/store",
            None,
        )
        .unwrap();

        assert_eq!(report.ready_class, SourceReadiness::NetworkRequired);
        assert_eq!(report.network_required_records.len(), 1);
        assert!(report.missing_records.is_empty());
        assert_eq!(report.next_actions.len(), 1);
        assert_eq!(report.next_actions[0].blocker_class, "network-required-source");
        assert_eq!(report.next_actions[0].command_hint, SOURCE_NEXT_ACTION_DECLARE_SOURCE);
    }

    #[test]
    fn source_offline_preflight_rejects_unpinned_imported_source() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, b"payload").unwrap();
        let fetcher = fixed_fetcher("file-src", &file_url(&payload));
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let roots = [("default".to_string(), root.clone())];
        let exported = export_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&exported, &state_dir, false).unwrap();

        let report = offline_preflight_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap();

        assert_eq!(report.ready_class, SourceReadiness::Unpinned);
        assert_eq!(report.unpinned_records.len(), 1);
        assert_eq!(report.next_actions.len(), 1);
        assert_eq!(report.next_actions[0].blocker_class, "unpinned-source-state");
        assert_eq!(report.next_actions[0].command_hint, SOURCE_NEXT_ACTION_PIN_IMPORTED);
    }

    #[test]
    fn connected_export_fetches_and_fixed_output_validates_missing_file_payload() {
        const PAYLOAD: &[u8] = b"connected source payload";
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, PAYLOAD).unwrap();
        let fetcher = fixed_fetcher_with_flat_blake3("connected-src", &file_url(&payload), PAYLOAD);
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let roots = [("default".to_string(), root)];

        let manifest = export_source_bundle_from_derivations_with_connected_fetch(
            &roots,
            &[],
            "/mantle/store",
            &temp.path().join("empty-state"),
        )
        .unwrap();

        assert_eq!(manifest.records.len(), 1);
        assert_eq!(manifest.records[0].files.len(), 1);
        assert_eq!(manifest.records[0].payload_bytes, u64::try_from(PAYLOAD.len()).unwrap());
        assert!(manifest.records[0].files[0].content_hex.is_some());
    }

    #[test]
    fn connected_export_rejects_fixed_output_hash_mismatch() {
        const PAYLOAD: &[u8] = b"connected source payload";
        const WRONG_PAYLOAD: &[u8] = b"wrong source payload";
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, PAYLOAD).unwrap();
        let fetcher = fixed_fetcher_with_flat_blake3("connected-src", &file_url(&payload), WRONG_PAYLOAD);
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let roots = [("default".to_string(), root)];

        let error = export_source_bundle_from_derivations_with_connected_fetch(
            &roots,
            &[],
            "/mantle/store",
            &temp.path().join("empty-state"),
        )
        .unwrap_err();

        let diagnostic = error.to_string();
        assert!(diagnostic.contains("hash mismatch"), "unexpected diagnostic: {diagnostic}");
        assert!(diagnostic.contains("validating captured source record"), "unexpected diagnostic: {diagnostic}");
    }

    #[test]
    fn cached_https_archive_keeps_its_upstream_identity_and_rejects_hash_drift() {
        use base64::Engine as _;
        use sha2::Digest as _;

        const URL: &str = "https://example.invalid/pinned-android-tool.zip";
        const PAYLOAD: &[u8] = b"small pinned tool archive";
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("tool.zip");
        fs::write(&archive, PAYLOAD).unwrap();
        let mut fetcher = fixed_fetcher("pinned-android-tool", URL);
        fetcher.fixed_output.as_mut().unwrap().hash =
            format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(PAYLOAD)));
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let roots = [("default".to_string(), root)];
        let planned = plan_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
        let captured = materialize_cached_fetch_record(&planned.records[0], &archive).unwrap();
        assert_eq!(captured.metadata[RECORD_METADATA_URL_KEY], URL);
        let manifest = assemble_source_bundle(vec![captured], "/mantle/store").unwrap();
        let state = temp.path().join("source-state");
        import_source_bundle(&manifest, &state, true).unwrap();
        let ready = offline_preflight_for_derivations(&roots, &state, "/mantle/store", None).unwrap();
        assert_eq!(ready.ready_class, SourceReadiness::Ready);

        fs::write(&archive, b"drifted archive").unwrap();
        let error = materialize_cached_fetch_record(&planned.records[0], &archive).unwrap_err();
        assert!(error.to_string().contains("hash mismatch"), "{error}");
    }

    // r[verify source_transports.source_bundle_realizes_fetcher_inputs]
    #[test]
    fn source_fetch_override_plan_materializes_pinned_file_fetcher_payload() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, b"payload").unwrap();
        let fetcher = fixed_fetcher("file-src", &file_url(&payload));
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let roots = [("default".to_string(), root.clone())];
        let exported = export_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&exported, &state_dir, true).unwrap();

        let plan = source_fetch_override_plan_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap();

        assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
        assert_eq!(plan.overrides.len(), 1);
        assert_eq!(plan.overrides[0].kind, crunch_build::FetchSourceOverrideKind::File);
        assert_eq!(plan.overrides[0].url, file_url(&payload));
        assert_eq!(fs::read(&plan.overrides[0].payload_path).unwrap(), b"payload");
        assert!(plan.overrides[0].source_state_blake3.len() == BLAKE3_HEX_BYTES);
    }

    #[tokio::test]
    async fn source_fetch_override_plan_routes_synthetic_file_and_blocks_tool_on_drift() {
        use base64::Engine as _;
        use sha2::Digest as _;
        use snix_build::buildservice::BuildService as _;

        if !(Path::new("/nix/store").exists()
            && std::process::Command::new("bwrap")
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success()))
        {
            eprintln!("skipping: /nix/store and bwrap are required");
            return;
        }

        const URL: &str = "https://example.invalid/android-synthetic-tool.tar.gz";
        const BYTES: &[u8] = b"small deterministic synthetic tool archive\n";
        const DRIFTED: &[u8] = b"changed synthetic tool archive\n";
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("synthetic-tool.tar.gz");
        fs::write(&payload, BYTES).unwrap();
        let pinned_sri =
            format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(BYTES)));
        let mut fetcher = fixed_fetcher("synthetic-android-tool-source", URL);
        fetcher.fixed_output.as_mut().unwrap().hash = pinned_sri.clone();
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let roots = [("default".to_string(), root)];
        let planned = plan_source_bundle_from_derivations(&roots, &[], "/nix/store").unwrap();
        assert_eq!(planned.records.len(), 1);
        assert_eq!(planned.records[0].metadata[RECORD_METADATA_URL_KEY], URL);
        let record = materialized_record_from_payload(&planned.records[0], &payload, false);
        let manifest = assemble_source_bundle(vec![record], "/nix/store").unwrap();
        let state = temp.path().join("source-state");
        import_source_bundle(&manifest, &state, true).unwrap();
        let plan = source_fetch_override_plan_for_derivations(&roots, &state, "/nix/store", None).unwrap();
        assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
        assert_eq!(plan.overrides.len(), 1);
        assert_eq!(plan.overrides[0].url, URL);
        assert_eq!(plan.overrides[0].kind, crunch_build::FetchSourceOverrideKind::File);
        assert_eq!(fs::read(&plan.overrides[0].payload_path).unwrap(), BYTES);

        let store = crunch_store::StoreHandle::open(crunch_store::StoreConfig::new(
            crunch_store::StoreBackend::Snix,
            temp.path().join("fetch-state"),
            temp.path().join("fetch-store"),
            "/nix/store".to_string(),
        ))
        .await
        .unwrap();
        let service = crunch_build::FetchBuildService::new(store.into_pipeline_store_parts().build_service_store)
            .with_source_overrides(plan.overrides.clone())
            .with_source_policy(crunch_build::FetchSourcePolicy::RequireOverride);
        let request = |url: &str| snix_build::buildservice::BuildRequest {
            command_args: vec!["builtin:fetchurl".to_string()],
            outputs: vec![PathBuf::from("nix/store/synthetic-android-source")],
            environment_vars: vec![snix_build::buildservice::EnvVar {
                key: "url".to_string(),
                value: url.to_string().into(),
            }],
            ..snix_build::buildservice::BuildRequest::default()
        };
        let fetched = service.do_build(request(URL)).await.unwrap();
        match &fetched.outputs[0].node {
            snix_castore::Node::File { digest, size, .. } => {
                assert_eq!(*digest, blake3::hash(BYTES).into());
                assert_eq!(*size, BYTES.len() as u64);
            }
            other => panic!("pinned synthetic archive must replay as a flat file: {other:?}"),
        }
        let unmatched_url = file_url(&payload);
        let unmatched = service.do_build(request(&unmatched_url)).await.unwrap_err();
        assert!(unmatched.to_string().contains("offline source policy rejected unmatched builtin fetch"));
        assert!(unmatched.to_string().contains(&unmatched_url));

        // Corrupt only the plan's scratch payload after import, never the pinned
        // source declaration or its original local fixture.
        fs::write(&plan.overrides[0].payload_path, DRIFTED).unwrap();
        let root_file = temp.path().join("synthetic-consumer.ncl");
        fs::write(
            &root_file,
            format!(
                r#"let fetch = import "fetch.ncl" in
let Derivation = import "derivation.ncl" in
({{name = "synthetic-android-tool-consumer",
   builder = "/bin/sh",
   args = ["-c", "printf TOOL_RAN > $out"],
   inputs = [fetch.fetchurl {{url = "{URL}", hash = "{pinned_sri}", name = "synthetic-android-tool-source"}}]}} | Derivation)"#
            ),
        )
        .unwrap();
        let output = tempfile::tempdir().unwrap();
        let build_state = tempfile::tempdir().unwrap();
        let keypair = crunch_build::load_keypair(
            "cache.example.com-1:cCta2MEsRNuYCgWYyeRXLyfoFpKhQJKn8gLMeXWAb7vIpRKKo/3JoxJ24OYa3DxT2JVV38KjK/1ywHWuMe2JEw==",
        )
        .unwrap();
        let trusted_keys = crunch_build::build_trusted_keys(&keypair, None);
        let config = crunch_pipeline::BuildConfig {
            file: root_file,
            import_paths: vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("lib").into_os_string()],
            output_dir: output.path().to_path_buf(),
            state_dir: build_state.path().to_path_buf(),
            backend: crunch_store::StoreBackend::Snix,
            base_state_dirs: Vec::new(),
            source_admission: None,
            store_dir: "/nix/store".to_string(),
            verbose: false,
            max_jobs: 2,
            scheduling_policy: crunch_pipeline::SchedulingPolicy::default(),
            substituter_urls: Vec::new(),
            hermeticity_mode: crunch_pipeline::HermeticityMode::Practical,
            build_cores: 1,
            keypair,
            trusted_keys,
            trust_unsigned: false,
            root_retention_source: None,
            root_registration: None,
            source_fetch_overrides: plan.overrides.clone(),
            remote_enabled: false,
            compile_driver_runtime: None,
            rust_wait_runtime: None,
            interchange_dir: None,
            pool_executor_factory: None,
        };
        let drifted = crunch_pipeline::build(&config).await.unwrap();
        assert!(drifted.outcomes.is_empty(), "changed source-plan bytes must not execute a dependent tool");
        let mismatch = drifted
            .failed
            .iter()
            .find_map(|failure| {
                assert_eq!(failure.error_class, crunch_build::BuildFailureClass::FixedOutputHashMismatch);
                failure.fod_mismatch.as_ref()
            })
            .unwrap_or_else(|| panic!("missing fixed-output drift reason: {:?}", drifted.failed));
        let observed_sri =
            format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(DRIFTED)));
        assert_eq!(mismatch.name, "synthetic-android-tool-source");
        assert_eq!(mismatch.expected_sri, pinned_sri);
        assert_eq!(mismatch.actual_sri, observed_sri);
        assert!(fs::read_dir(output.path()).unwrap().next().is_none(), "tool output marker must remain absent");
    }

    #[test]
    fn source_fetch_override_plan_deduplicates_identical_url_kind_payloads() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, b"payload").unwrap();
        let payload_url = file_url(&payload);
        let first = fixed_fetcher("first-src", &payload_url);
        let second = fixed_fetcher("second-src", &payload_url);
        let root = root_derivation(vec![
            crunch_glue::Input::Derivation(Box::new(first)),
            crunch_glue::Input::Derivation(Box::new(second)),
        ]);
        let roots = [("default".to_string(), root.clone())];
        let exported = export_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&exported, &state_dir, true).unwrap();

        let plan = source_fetch_override_plan_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap();

        assert_eq!(plan.overrides.len(), 1);
        assert_eq!(plan.overrides[0].url, payload_url);
    }

    #[test]
    fn source_fetch_override_mapping_rejects_conflicting_payloads() {
        let url = "https://example.invalid/source.tar";
        let key: SourceOverrideKey = ("tarball", url.to_string(), None);
        let mut mappings = BTreeMap::new();

        assert!(admit_source_override_mapping(&mut mappings, key.clone(), "digest-a".to_string(), url).unwrap());
        let error = admit_source_override_mapping(&mut mappings, key, "digest-b".to_string(), url).unwrap_err();

        assert!(error.to_string().contains("conflicting source override mapping"));
        assert!(error.to_string().contains(url));
    }

    #[test]
    fn source_fetch_override_plan_rejects_unpinned_imported_fetcher_payload() {
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        fs::write(&payload, b"payload").unwrap();
        let fetcher = fixed_fetcher("file-src", &file_url(&payload));
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
        let roots = [("default".to_string(), root.clone())];
        let exported = export_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
        let state_dir = temp.path().join("state");
        import_source_bundle(&exported, &state_dir, false).unwrap();

        let err = source_fetch_override_plan_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap_err();

        assert!(err.to_string().contains("offline source preflight is not ready"));
        assert!(err.to_string().contains("Unpinned"));
    }

    // r[verify source_transports.source_bundle_realizes_fetcher_inputs]
    #[test]
    fn source_fetch_override_plan_materializes_tarball_and_vcs_payloads() {
        let temp = tempfile::tempdir().unwrap();
        let tar_payload = temp.path().join("tar-payload");
        let tar_archive = temp.path().join("source.tar");
        let vcs_payload = temp.path().join("vcs-payload");
        write_fixture(&tar_payload);
        write_test_tar_archive(&tar_payload, &tar_archive);
        write_fixture(&vcs_payload);
        let mut tarball = fixed_fetcher("tar-src", "https://example.invalid/source.tar");
        tarball.env.insert(FETCH_ENV_UNPACK_KEY.to_string(), "1".to_string());
        let mut vcs = fixed_fetcher("repo-src", "https://example.invalid/repo.git");
        vcs.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
        vcs.env
            .insert(FETCH_ENV_REV_KEY.to_string(), "0123456789abcdef0123456789abcdef01234567".to_string());
        let root = root_derivation(vec![
            crunch_glue::Input::Derivation(Box::new(tarball)),
            crunch_glue::Input::Derivation(Box::new(vcs)),
        ]);
        let roots = [("default".to_string(), root.clone())];
        let planned = plan_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
        let tar_record = planned.records.iter().find(|record| record.kind == SourceRecordKind::FixedUrl).unwrap();
        let vcs_record = planned.records.iter().find(|record| record.kind == SourceRecordKind::VcsSnapshot).unwrap();
        let imported = vec![
            materialized_record_from_payload(tar_record, &tar_archive, false),
            materialized_record_from_payload(vcs_record, &vcs_payload, true),
        ];
        let state_dir = temp.path().join("state");
        let source_state_manifest = assemble_source_bundle(imported, "/mantle/store").unwrap();
        import_source_bundle(&source_state_manifest, &state_dir, true).unwrap();

        let plan = source_fetch_override_plan_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap();

        assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
        assert_eq!(plan.overrides.len(), 2);
        let tar_override = plan
            .overrides
            .iter()
            .find(|source_override| source_override.kind == crunch_build::FetchSourceOverrideKind::Tarball)
            .unwrap();
        let vcs_override = plan
            .overrides
            .iter()
            .find(|source_override| source_override.kind == crunch_build::FetchSourceOverrideKind::Git)
            .unwrap();
        assert!(tar_override.payload_path.join("src/main.txt").exists());
        assert!(vcs_override.payload_path.join("src/main.txt").exists());
        assert_eq!(vcs_override.rev.as_deref(), Some("0123456789abcdef0123456789abcdef01234567"));
    }

    #[test]
    fn source_fetch_override_plan_rejects_wrong_vcs_revision_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let vcs_payload = temp.path().join("vcs-payload");
        write_fixture(&vcs_payload);
        let expected_revision = "0123456789abcdef0123456789abcdef01234567";
        let wrong_revision = "89abcdef0123456789abcdef0123456789abcdef";
        let mut vcs = fixed_fetcher("repo-src", "https://example.invalid/repo.git");
        vcs.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
        vcs.env.insert(FETCH_ENV_REV_KEY.to_string(), expected_revision.to_string());
        let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(vcs))]);
        let roots = [("default".to_string(), root.clone())];
        let planned = plan_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
        let mut wrong_record = materialized_record_from_payload(&planned.records[0], &vcs_payload, true);
        wrong_record.metadata.insert(FETCH_ENV_REV_KEY.to_string(), wrong_revision.to_string());
        wrong_record.content_blake3 =
            digest_source_record_content(&wrong_record.kind, &wrong_record.metadata, &wrong_record.files).unwrap();
        let state_dir = temp.path().join("state");
        let source_state_manifest = assemble_source_bundle(vec![wrong_record], "/mantle/store").unwrap();
        import_source_bundle(&source_state_manifest, &state_dir, true).unwrap();

        let err = source_fetch_override_plan_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap_err();

        assert!(err.to_string().contains("offline source preflight is not ready"));
        assert!(err.to_string().contains("Stale"));
    }

    #[test]
    fn source_offline_preflight_reports_unsupported_adapter() {
        let temp = tempfile::tempdir().unwrap();
        write_fixture(temp.path());
        let spec = SourceSpec {
            kind: SourceRecordKind::PackageMirror,
            identity: "unsupported-adapter".to_string(),
            path: temp.path().to_path_buf(),
            adapter: Some(adapter_with_extra(ADAPTER_EXTRA_UNSUPPORTED_KEY, ADAPTER_EXTRA_TRUE_VALUE)),
        };
        let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();
        let report = offline_preflight_for_manifest(&manifest, &temp.path().join("state"), None).unwrap();

        assert_eq!(report.ready_class, SourceReadiness::Unsupported);
        assert_eq!(report.unsupported_records, vec!["unsupported-adapter".to_string()]);
        assert!(
            report.next_actions.iter().any(|action| action.blocker_class == "unsupported-source-adapter"
                && action.command_hint == SOURCE_NEXT_ACTION_INSPECT_ADAPTER),
            "next actions should include unsupported adapter remediation: {:#?}",
            report.next_actions
        );
    }

    #[test]
    fn refresh_mantle_source_writes_only_changed_record_and_verifies_blake3() {
        let temp = tempfile::tempdir().unwrap();
        let input = source_built_fixed_point_profile_fixture(temp.path());
        let manifest_v1 = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
        let shared_dir = temp.path().join("run").join(SHARED_SOURCE_RECORDS_DIR_NAME);
        let profile_v1 = temp.path().join("run/cohort-1/source-profile.json");
        let profile_v2 = temp.path().join("run/cohort-2/source-profile.json");
        write_referenced_source_bundle(&profile_v1, &shared_dir, &manifest_v1, false).unwrap();

        let original_mantle =
            require_single_profile_record(&manifest_v1, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
        for record in &manifest_v1.records {
            let record_path = shared_dir.join(format!("{}.json", record.content_blake3));
            fs::File::options()
                .write(true)
                .open(&record_path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(old))
                .unwrap();
        }

        let replacement_root = temp.path().join("replacement-mantle-source");
        write_fixture(&replacement_root);
        fs::write(replacement_root.join("src/main.txt"), b"updated mantle source v2").unwrap();
        fs::create_dir_all(profile_v2.parent().unwrap()).unwrap();
        cmd_source(
            crate::SourceAction::Bundle {
                action: crate::SourceBundleAction::RefreshMantleSource {
                    from: profile_v1.clone(),
                    mantle_source: replacement_root,
                    include_bundles: Vec::new(),
                    to: profile_v2.clone(),
                },
            },
            temp.path(),
            temp.path(),
            crunch_store::StoreBackend::Snix,
            "/mantle/store",
            true,
        )
        .unwrap();

        let hydrated_v2 = read_source_bundle(&profile_v2).unwrap();
        validate_manifest(&hydrated_v2).unwrap();
        assert_ne!(hydrated_v2.manifest_blake3, manifest_v1.manifest_blake3);
        let updated_mantle =
            require_single_profile_record(&hydrated_v2, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap();
        assert_ne!(updated_mantle.content_blake3, original_mantle.content_blake3);

        for record in manifest_v1.records.iter().filter(|r| r.identity != original_mantle.identity) {
            let unchanged_path = shared_dir.join(format!("{}.json", record.content_blake3));
            assert_eq!(fs::metadata(unchanged_path).unwrap().modified().unwrap(), old);
        }
        let changed_path = shared_dir.join(format!("{}.json", updated_mantle.content_blake3));
        assert_ne!(fs::metadata(changed_path).unwrap().modified().unwrap(), old);

        let raw_v2: serde_json::Value = serde_json::from_slice(&fs::read(&profile_v2).unwrap()).unwrap();
        assert_eq!(raw_v2["format"], SOURCE_BUNDLE_REF_FORMAT);
    }

    #[test]
    fn shared_tree_materialization_hard_links_and_corrupted_shared_record_fails_closed() {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;

        let temp = tempfile::tempdir().unwrap();
        let fixture_path = temp.path().join("shared-tree-payload.txt");
        fs::write(&fixture_path, b"shared-tree-fixture-bytes").unwrap();
        let manifest = plan_source_bundle(
            &[SourceSpec {
                kind: SourceRecordKind::LocalPath,
                identity: "shared-tree-test".to_string(),
                path: fixture_path,
                adapter: None,
            }],
            "/mantle/store",
        )
        .unwrap();
        let record = &manifest.records[0];
        let shared_dir = temp.path().join(SHARED_SOURCE_RECORDS_DIR_NAME);
        let root_a = temp.path().join("cohort-a/inputs/alpha");
        let root_b = temp.path().join("cohort-b/inputs/alpha");

        let stats_a = materialize_source_record_payload_shared(record, &root_a, Some(&shared_dir)).unwrap();
        assert_eq!(stats_a.bytes_written, record.payload_bytes);
        assert_eq!(stats_a.bytes_shared, 0);

        let stats_b = materialize_source_record_payload_shared(record, &root_b, Some(&shared_dir)).unwrap();
        assert_eq!(stats_b.bytes_written, 0);
        assert_eq!(stats_b.bytes_shared, record.payload_bytes);

        let rel_file = &record.files[0].path;
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(root_a.join(rel_file)).unwrap().ino(),
            fs::metadata(root_b.join(rel_file)).unwrap().ino()
        );

        let cached_file = shared_dir.join(SHARED_TREES_DIR_NAME).join(&record.content_blake3).join(rel_file);
        fs::write(&cached_file, b"tampered-bytes").unwrap();
        let root_c = temp.path().join("cohort-c/inputs/alpha");
        let err = materialize_source_record_payload_shared(record, &root_c, Some(&shared_dir)).unwrap_err();
        assert!(
            err.to_string().contains("failed integrity verification") || err.to_string().contains("differs"),
            "{err}"
        );

        let bundle_path = temp.path().join("ref-bundle.json");
        write_referenced_source_bundle(&bundle_path, &shared_dir, &manifest, false).unwrap();
        let shared_record_file = shared_dir.join(format!("{}.json", record.content_blake3));
        fs::write(&shared_record_file, b"{corrupt").unwrap();
        assert!(read_source_bundle(&bundle_path).is_err());
    }

    #[test]
    fn shared_import_hard_links_records_and_writes_compact_ref_pin() {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;

        let temp = tempfile::tempdir().unwrap();
        let fixture_path = temp.path().join("shared-import-payload.txt");
        fs::write(&fixture_path, b"shared-import-fixture-bytes").unwrap();
        let manifest = plan_source_bundle(
            &[SourceSpec {
                kind: SourceRecordKind::LocalPath,
                identity: "shared-import-test".to_string(),
                path: fixture_path,
                adapter: None,
            }],
            "/mantle/store",
        )
        .unwrap();
        let shared_dir = temp.path().join(SHARED_SOURCE_RECORDS_DIR_NAME);
        write_referenced_source_bundle(&temp.path().join("ref.json"), &shared_dir, &manifest, false).unwrap();

        let state_dir = temp.path().join("native-state");
        let (report, stats) = import_source_bundle_shared(&manifest, &state_dir, true, Some(&shared_dir)).unwrap();
        assert_eq!(report.imported_count, 1);
        assert!(stats.bytes_shared > 0);

        let record_name = format!("{}.json", manifest.records[0].content_blake3);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(shared_dir.join(&record_name)).unwrap().ino(),
            fs::metadata(source_records_dir(&state_dir).join(&record_name)).unwrap().ino()
        );

        let pin_path = source_pins_dir(&state_dir).join(format!("{}.json", manifest.manifest_blake3));
        let raw_pin: serde_json::Value = serde_json::from_slice(&fs::read(&pin_path).unwrap()).unwrap();
        assert_eq!(raw_pin["format"], SOURCE_BUNDLE_REF_FORMAT);
        let pinned = read_pinned_source_records(&state_dir).unwrap();
        assert!(pinned.iter().any(|record| record.content_blake3 == manifest.records[0].content_blake3));
    }

    #[test]
    fn source_offline_preflight_reports_untrusted_adapter() {
        let temp = tempfile::tempdir().unwrap();
        write_fixture(temp.path());
        let spec = SourceSpec {
            kind: SourceRecordKind::PackageMirror,
            identity: "untrusted-adapter".to_string(),
            path: temp.path().to_path_buf(),
            adapter: Some(adapter_with_extra(ADAPTER_EXTRA_TRUSTED_PROVENANCE_KEY, "false")),
        };
        let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();
        import_source_bundle(&manifest, &temp.path().join("state"), true).unwrap();
        let report = offline_preflight_for_manifest(&manifest, &temp.path().join("state"), None).unwrap();

        assert_eq!(report.ready_class, SourceReadiness::Untrusted);
        assert_eq!(report.untrusted_records, vec!["untrusted-adapter".to_string()]);
        assert_eq!(report.next_actions.len(), 1);
        assert_eq!(report.next_actions[0].blocker_class, "untrusted-source-adapter");
        assert_eq!(report.next_actions[0].command_hint, SOURCE_NEXT_ACTION_TRUST_PROVENANCE);
    }

    #[test]
    fn source_offline_preflight_allows_roots_without_source_requirements() {
        let temp = tempfile::tempdir().unwrap();
        let root = root_derivation(Vec::new());

        let report = offline_preflight_for_derivations(
            &[("default".to_string(), root)],
            &temp.path().join("state"),
            "/mantle/store",
            None,
        )
        .unwrap();

        assert_eq!(report.ready_class, SourceReadiness::Ready);
        assert_eq!(report.record_count, 0);
        assert!(report.manifest_blake3.is_none());
        assert!(report.next_actions.is_empty());
    }

    #[test]
    fn source_bundle_walks_lazy_derivation_files_without_recursive_expansion() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root.ncl");
        let source = temp.path().join("source.ncl");
        fs::write(&root, r#"{ name = "root", builder = "/bin/sh", inputs = [{ derivation_file = "source.ncl" }] }"#)
            .unwrap();
        fs::write(
            &source,
            r#"{
              name = "fixture-source",
              builder = "builtin:fetchurl",
              env = { url = "https://example.invalid/source.tar" },
              fixed_output = {
                hash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                algo = "sha256",
                mode = "flat",
              },
            }"#,
        )
        .unwrap();

        let records = collect_build_source_records_from_files(&[root], &[], "/mantle/store").unwrap();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].metadata.get(RECORD_METADATA_NAME_KEY).map(String::as_str), Some("fixture-source"));
        assert_eq!(
            records[0].metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str),
            Some("https://example.invalid/source.tar")
        );
    }

    #[test]
    fn source_bundle_rejects_lazy_derivation_file_cycles() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first.ncl");
        let second = temp.path().join("second.ncl");
        fs::write(&first, r#"{ name = "first", builder = "/bin/sh", inputs = [{ derivation_file = "second.ncl" }] }"#)
            .unwrap();
        fs::write(&second, r#"{ name = "second", builder = "/bin/sh", inputs = [{ derivation_file = "first.ncl" }] }"#)
            .unwrap();

        let error = collect_build_source_records_from_files(&[first], &[], "/mantle/store").unwrap_err();

        assert!(error.to_string().contains("derivation-file cycle detected"));
        assert!(!error.to_string().contains("resolved derivation"));
    }

    #[test]
    #[cfg(unix)]
    fn source_bundle_rejects_unsafe_symlink() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        symlink("../escape", temp.path().join("bad-link")).unwrap();
        let spec = SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "fixture".to_string(),
            path: temp.path().to_path_buf(),
            adapter: None,
        };
        let err = plan_source_bundle(&[spec], "/mantle/store").unwrap_err();
        assert!(err.to_string().contains("unsafe source symlink"));
    }

    #[test]
    fn source_bundle_rejects_file_below_symlink_record() {
        let content = b"payload";
        let regular = SourceFileEntry {
            path: "link/payload.txt".to_string(),
            file_type: SourceFileType::Regular,
            executable: false,
            size: u64::try_from(content.len()).unwrap(),
            content_hex: Some(HEXLOWER.encode(content)),
            symlink_target: None,
            chunk_index: None,
            chunk_count: None,
            blake3: blake3::hash(content).to_hex().to_string(),
        };
        let symlink = SourceFileEntry {
            path: "link".to_string(),
            file_type: SourceFileType::Symlink,
            executable: false,
            size: SYMLINK_PAYLOAD_BYTES,
            content_hex: None,
            symlink_target: Some("safe-target".to_string()),
            chunk_index: None,
            chunk_count: None,
            blake3: blake3::hash(b"symlink\0link\0safe-target").to_hex().to_string(),
        };
        let files = vec![symlink, regular];
        let content_blake3 =
            digest_source_record_content(&SourceRecordKind::LocalPath, &BTreeMap::new(), &files).unwrap();
        let record = SourceRecord {
            kind: SourceRecordKind::LocalPath,
            identity: "symlink-descendant".to_string(),
            store_prefix: None,
            adapter: None,
            metadata: BTreeMap::new(),
            payload_bytes: u64::try_from(content.len()).unwrap(),
            content_blake3,
            files,
            store_path_attestation: None,
        };

        let err = validate_source_record(&record, ManifestPayloadValidation::VerifyPayloads).unwrap_err();
        assert!(err.to_string().contains("below symlink"));
    }
}

#[cfg(test)]
mod readback_tests {

    use super::*;

    /// Plan a one-record manifest over a temporary payload.
    fn manifest_for(temp: &tempfile::TempDir, identity: &str) -> SourceBundleManifest {
        let payload = temp.path().join(format!("payload-{identity}.txt"));
        fs::write(&payload, b"payload").unwrap();
        let spec = SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: identity.to_string(),
            path: payload,
            adapter: None,
        };
        plan_source_bundle(&[spec], "/mantle/store").unwrap()
    }

    #[test]
    fn a_bundle_that_reads_back_as_written_is_completed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bundle.json");
        let manifest = manifest_for(&temp, "alpha");
        write_source_bundle(&path, &manifest).unwrap();
        assert_eq!(observed_source_bundle_bytes(&path, &manifest).unwrap(), fs::metadata(&path).unwrap().len());
    }

    #[test]
    fn a_missing_bundle_is_rejected_before_reporting() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = manifest_for(&temp, "alpha");
        let missing = temp.path().join("absent.json");
        let error = observed_source_bundle_bytes(&missing, &manifest).expect_err("a missing bundle must fail");
        assert!(error.to_string().contains("did not read back"), "{error}");
    }

    #[test]
    fn a_bundle_that_reads_back_as_a_different_manifest_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bundle.json");
        let written = manifest_for(&temp, "alpha");
        let other = manifest_for(&temp, "beta");
        write_source_bundle(&path, &written).unwrap();
        assert!(observed_source_bundle_bytes(&path, &other).is_err());
        assert!(observed_source_bundle_bytes(&path, &written).is_ok());
    }
    #[test]
    fn imported_state_readback_detects_missing_artifacts_after_replay() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = manifest_for(&temp, "replay");
        let state_dir = temp.path().join("state");
        let first = import_source_bundle(&manifest, &state_dir, true).unwrap();
        let replay = import_source_bundle(&manifest, &state_dir, true).unwrap();
        assert_eq!(first.imported_count, 1);
        assert_eq!(replay.skipped_present_count, 1);
        assert_eq!(observed_imported_source_state(&manifest, &state_dir, true).unwrap(), 1);
        let record_path = source_records_dir(&state_dir).join(format!("{}.json", manifest.records[0].content_blake3));
        fs::remove_file(record_path).unwrap();
        assert!(observed_imported_source_state(&manifest, &state_dir, true).is_err());
    }

    #[test]
    fn late_record_conflict_preserves_records_pins_and_readiness() {
        let temp = tempfile::tempdir().unwrap();
        let first_path = temp.path().join("alpha.txt");
        let last_path = temp.path().join("zeta.txt");
        fs::write(&first_path, b"first-payload").unwrap();
        fs::write(&last_path, b"last-payload").unwrap();
        let manifest = plan_source_bundle(
            &[
                SourceSpec {
                    kind: SourceRecordKind::LocalPath,
                    identity: "alpha".to_string(),
                    path: first_path,
                    adapter: None,
                },
                SourceSpec {
                    kind: SourceRecordKind::LocalPath,
                    identity: "zeta".to_string(),
                    path: last_path,
                    adapter: None,
                },
            ],
            "/mantle/store",
        )
        .unwrap();
        let state = temp.path().join("state");
        let records = source_records_dir(&state);
        fs::create_dir_all(&records).unwrap();
        let mut conflicting = manifest.records[1].clone();
        conflicting.identity = "old-authority".to_string();
        let target = records.join(format!("{}.json", conflicting.content_blake3));
        fs::write(&target, serde_json::to_vec(&conflicting).unwrap()).unwrap();
        let bytes_before = fs::read(&target).unwrap();
        let readiness_before = verify_source_bundle_state(&manifest, &state).unwrap();
        assert!(import_source_bundle(&manifest, &state, true).is_err());
        assert_eq!(fs::read(&target).unwrap(), bytes_before);
        assert_eq!(verify_source_bundle_state(&manifest, &state).unwrap(), readiness_before);
        assert!(!records.join(format!("{}.json", manifest.records[0].content_blake3)).exists());
        assert!(!source_pins_dir(&state).exists());
        assert_eq!(fs::read_dir(records).unwrap().count(), 1);
    }

    #[test]
    fn pin_conflict_is_rejected_before_record_publication() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = manifest_for(&temp, "alpha");
        let state = temp.path().join("state");
        let pins = source_pins_dir(&state);
        fs::create_dir_all(&pins).unwrap();
        let target = pins.join(format!("{}.json", manifest.manifest_blake3));
        fs::write(&target, b"unrelated durable authority").unwrap();
        assert!(import_source_bundle(&manifest, &state, true).is_err());
        assert_eq!(fs::read(target).unwrap(), b"unrelated durable authority");
        assert!(!source_records_dir(&state).exists());
    }

    #[test]
    fn record_publication_never_replaces_an_existing_identity() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = manifest_for(&temp, "alpha");
        let target = temp.path().join("record.json");
        fs::write(&target, b"existing authority").unwrap();
        assert!(write_record_atomically(&target, &manifest.records[0]).is_err());
        assert_eq!(fs::read(target).unwrap(), b"existing authority");
    }

    #[test]
    fn identical_import_preserves_record_and_pin_modification_times() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = manifest_for(&temp, "alpha");
        let state = temp.path().join("state");
        import_source_bundle(&manifest, &state, true).unwrap();
        let record = source_records_dir(&state).join(format!("{}.json", manifest.records[0].content_blake3));
        let pin = source_pins_dir(&state).join(format!("{}.json", manifest.manifest_blake3));
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        for path in [&record, &pin] {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(old))
                .unwrap();
        }
        let result = import_source_bundle(&manifest, &state, true).unwrap();
        assert_eq!(result.imported_count, 0);
        assert_eq!(result.skipped_present_count, 1);
        assert_eq!(fs::metadata(record).unwrap().modified().unwrap(), old);
        assert_eq!(fs::metadata(pin).unwrap().modified().unwrap(), old);
    }

    #[test]
    fn conflicting_storage_identities_within_one_bundle_are_write_free() {
        let temp = tempfile::tempdir().unwrap();
        let mut records = manifest_for(&temp, "alpha").records;
        let mut alias = records[0].clone();
        alias.identity = "zeta".to_string();
        records.push(alias);
        let manifest = assemble_source_bundle(records, "/mantle/store").unwrap();
        let state = temp.path().join("state");
        assert!(import_source_bundle(&manifest, &state, true).is_err());
        assert!(!state.exists());
    }
}

#[cfg(test)]
mod import_accounting_tests {
    use super::*;

    /// Build one import report with the given counts and declared records.
    fn report(imported_count: u32, skipped_present_count: u32, declared: usize) -> SourceBundleImportReport {
        let records = (0..declared)
            .map(|index| SourceRecordSummary {
                kind: SourceRecordKind::LocalPath,
                identity: format!("record-{index}"),
                payload_bytes: 0,
                content_blake3: "0".repeat(64),
                file_count: 0,
            })
            .collect();
        SourceBundleImportReport {
            imported_count,
            skipped_present_count,
            pinned: false,
            manifest_blake3: "0".repeat(64),
            records,
            non_claim: SOURCE_BUNDLE_NON_CLAIM,
        }
    }

    #[test]
    fn an_import_that_accounts_for_every_record_is_completed() {
        assert_eq!(validated_import_accounting(&report(2, 1, 3)).unwrap(), 3);
        assert_eq!(validated_import_accounting(&report(3, 0, 3)).unwrap(), 3);
        assert_eq!(validated_import_accounting(&report(0, 3, 3)).unwrap(), 3);
        assert_eq!(validated_import_accounting(&report(0, 0, 0)).unwrap(), 0);
    }

    #[test]
    fn an_import_that_leaves_a_record_unaccounted_is_rejected() {
        let error = validated_import_accounting(&report(1, 1, 3)).expect_err("2 of 3 must fail closed");
        assert!(error.to_string().contains("accounted for 2 of 3"), "{error}");
    }

    #[test]
    fn an_import_that_counts_more_records_than_declared_is_rejected() {
        assert!(validated_import_accounting(&report(2, 2, 3)).is_err());
        assert!(validated_import_accounting(&report(1, 0, 0)).is_err());
    }
}
