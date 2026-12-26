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

use crunch_store::Blake3Hex;
use crunch_store::store_prefix::MANTLE_STORE_ROOT;
use data_encoding::HEXLOWER;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use serde::Deserialize;
use serde::Serialize;
use url::Url;

use crate::errors::RunError;

mod bootstrap_profile;
mod cli;
mod materialize;
#[cfg(test)]
mod tests;
mod vendor;

pub(crate) use bootstrap_profile::SourceBuiltFixedPointProfileRecords;
use bootstrap_profile::bootstrap_profile_record;
pub use bootstrap_profile::bootstrap_source_bundle_profile_report;
use bootstrap_profile::lock_vendor_acquisition_record;
pub use bootstrap_profile::plan_bootstrap_source_bundle_profile;
use bootstrap_profile::plan_self_build_hydration;
pub use bootstrap_profile::plan_source_built_mantle_source_refresh;
pub use bootstrap_profile::plan_source_built_vendor_inputs_refresh;
use bootstrap_profile::read_lock_vendor_bounded;
use bootstrap_profile::require_single_profile_record;
pub(crate) use bootstrap_profile::source_built_fixed_point_profile_records;
#[cfg(test)]
use bootstrap_profile::source_built_mantle_source_record;
use bootstrap_profile::unique_hydration_record_index;
use bootstrap_profile::validate_bootstrap_provider_kind;
use bootstrap_profile::validate_lock_vendor_parent_identity;
pub use cli::SourceCliContext;
pub use cli::cmd_source;
use cli::collect_build_source_records_from_files;
use cli::export_from_cli_inputs;
#[cfg(test)]
use cli::materialize_cached_fetch_record;
#[cfg(test)]
use cli::merge_identical_source_records;
use cli::plan_from_cli_inputs;
pub use cli::print_offline_preflight_report;
use cli::read_refresh_supplemental_bundle_records;
use cli::read_supplemental_bundle_records;
pub use cli::render_json;
#[cfg(test)]
use cli::validated_import_accounting;
#[cfg(test)]
use materialize::SourceOverrideKey;
#[cfg(test)]
use materialize::admit_source_override_mapping;
use materialize::bootstrap_provider_archive_record_matches;
use materialize::checked_u32;
use materialize::fixed_fetcher_source_record;
pub(crate) use materialize::import_constructed_store_path_source;
use materialize::local_file_url_path;
use materialize::materialize_export_records;
use materialize::materialize_export_records_with_connected_fetch;
pub(crate) use materialize::materialize_imported_source_record_for_store_path;
pub(crate) use materialize::materialize_source_record_exact_payload;
pub(crate) use materialize::materialize_source_record_for_offline_use;
pub(crate) use materialize::materialize_source_record_from_path;
pub(crate) use materialize::materialize_source_record_payload;
pub(crate) use materialize::materialize_source_record_payload_shared;
pub use materialize::merge_source_fetch_overrides;
use materialize::push_bounded_source_record;
#[cfg(test)]
use materialize::source_fetch_override_kind;
use materialize::source_fetch_overrides_for_manifest;
pub(crate) use materialize::source_record_is_fetcher_input;
#[cfg(test)]
use materialize::source_record_is_legacy_provider_fetch;
#[cfg(test)]
use materialize::source_record_uses_canonical_chunks;
use materialize::store_path_source_record;
use materialize::verify_imported_record_fixed_output;
#[cfg(test)]
use materialize::walk_derivation_source_records;
pub use vendor::LockVendorHydrationRequest;
pub use vendor::hydrate_lock_vendor_source_bundle;
use vendor::lock_vendor_tree_receipt;
use vendor::offline_cache_physical_path;
pub use vendor::offline_vendor_cache_overrides;
pub(crate) use vendor::verify_signed_store_root;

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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_count: Option<u32>,
    pub blake3: Blake3Hex,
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
    #[serde(skip_serializing_if = "Option::is_none")]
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
    #[serde(skip_serializing_if = "Option::is_none")]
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

impl<'a> SourceStoreTrust<'a> {
    pub const fn new(
        output_dir: &'a Path,
        backend: crunch_store::StoreBackend,
        trusted_keys: &'a [nix_compat::narinfo::VerifyingKey],
    ) -> Self {
        Self {
            output_dir,
            backend,
            trusted_keys,
        }
    }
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

struct SourceBundleExportRequest<'a> {
    sources: &'a [String],
    roots: &'a [PathBuf],
    imports: &'a [PathBuf],
    cached_fetches: &'a [String],
    is_fetching_missing: bool,
}

/// Host authority for capturing, reading, and synthesizing source bundles.
trait SourceBundleCapturePort {
    fn capture(
        &mut self,
        sources: &[String],
        roots: &[PathBuf],
        imports: &[PathBuf],
        prefix: &str,
    ) -> Result<SourceBundleManifest, RunError>;
    fn export(
        &mut self,
        request: &SourceBundleExportRequest<'_>,
        context: &SourceBundleCliContext<'_>,
    ) -> Result<(SourceBundleManifest, u32), RunError>;
    fn read(&mut self, path: &Path) -> Result<(SourceBundleManifest, u64), RunError>;
    fn read_with_records_dir(&mut self, path: &Path) -> Result<(SourceBundleManifest, u64, Option<PathBuf>), RunError>;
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
}

/// Host authority for publishing, importing, hydrating, and preflighting state.
trait SourceBundleStatePort {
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
        request: LockVendorHydrationRequest<'_>,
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
}

/// Host authority for readback confirmation and report rendering.
trait SourceBundleConfirmPort {
    fn preflight_manifest(
        &mut self,
        manifest: &SourceBundleManifest,
        state: &Path,
        trust: Option<&SourceStoreTrust<'_>>,
    ) -> Result<SourceOfflinePreflightReport, RunError>;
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

/// Host authority selected by the source command before executing its plan.
trait SourceBundleEffectPort: SourceBundleCapturePort + SourceBundleStatePort + SourceBundleConfirmPort {}

struct SourceBundleFilePort;

impl SourceBundleCapturePort for SourceBundleFilePort {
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
        request: &SourceBundleExportRequest<'_>,
        context: &SourceBundleCliContext<'_>,
    ) -> Result<(SourceBundleManifest, u32), RunError> {
        export_from_cli_inputs(request, context.store_prefix, context.state_dir)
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
}

impl SourceBundleStatePort for SourceBundleFilePort {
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
        request: LockVendorHydrationRequest<'_>,
    ) -> Result<SelfBuildHydrationReport, RunError> {
        hydrate_lock_vendor_source_bundle(request)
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
}

impl SourceBundleConfirmPort for SourceBundleFilePort {
    fn preflight_manifest(
        &mut self,
        manifest: &SourceBundleManifest,
        state: &Path,
        trust: Option<&SourceStoreTrust<'_>>,
    ) -> Result<SourceOfflinePreflightReport, RunError> {
        offline_preflight_for_manifest(manifest, state, trust)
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

impl SourceBundleEffectPort for SourceBundleFilePort {}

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
        MANTLE_STORE_ROOT,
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
    let specs = collect_bound_foreign_source_specs(&requirements_by_payload, requirements.len(), bindings)?;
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
        bind_foreign_source_record_metadata(record, requirement, binding)?;
    }
    manifest.manifest_blake3 = digest_manifest_without_digest(&manifest)?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn collect_bound_foreign_source_specs(
    requirements_by_payload: &BTreeMap<&str, &crate::foreign_graph_compiler::CompiledSourceRequirement>,
    expected_requirement_count: usize,
    bindings: &[ForeignSourcePathBinding],
) -> Result<Vec<SourceSpec>, RunError> {
    let mut seen = BTreeSet::new();
    let mut specs = Vec::with_capacity(bindings.len());
    for binding in bindings {
        if !requirements_by_payload.contains_key(binding.payload_id.as_str()) {
            return Err(RunError::Internal(format!(
                "foreign source binding has no plan requirement: {}",
                binding.payload_id
            )));
        }
        if seen.len() >= bindings.len() {
            return Err(RunError::Internal("foreign source binding set exceeded input count".to_string()));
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
    if seen.len() != expected_requirement_count {
        return Err(RunError::Internal("foreign source bindings do not cover every plan requirement".to_string()));
    }
    Ok(specs)
}

fn bind_foreign_source_record_metadata(
    record: &mut SourceRecord,
    requirement: &crate::foreign_graph_compiler::CompiledSourceRequirement,
    binding: &ForeignSourcePathBinding,
) -> Result<(), RunError> {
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
    Ok(())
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
    if let Err(error) = write_result {
        if let Err(cleanup_error) = fs::remove_file(&stage)
            && cleanup_error.kind() != ErrorKind::NotFound
        {
            return Err(RunError::Internal(format!(
                "{error}; additionally failed cleaning source bundle stage {}: {cleanup_error}",
                stage.display()
            )));
        }
        return Err(error);
    }
    Ok(())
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
    let plans = plan_source_bundle_import(manifest, &records_dir)?;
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

fn plan_source_bundle_import(
    manifest: &SourceBundleManifest,
    records_dir: &Path,
) -> Result<Vec<(PathBuf, crate::source_observation::RecordIngestOutcome, SourceRecordSummary)>, RunError> {
    // Decide the complete batch before creating directories, records, or pins.
    // A conflict late in the bundle must not publish an earlier addition.
    let mut identities = BTreeMap::new();
    manifest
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
        .collect()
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

#[derive(Clone, Copy)]
struct SourcePayloadCollectionPolicy<'a> {
    is_skipping_git_dir: bool,
    is_chunking_large_files: bool,
    root_entry_allowlist: Option<&'a [&'a str]>,
    is_skipping_lock_vendor_table: bool,
}

fn source_record_from_path(request: SourceRecordPathRequest<'_>) -> Result<SourceRecord, RunError> {
    validate_identity(&request.identity)?;
    validate_adapter_metadata(request.adapter.as_ref())?;
    let (files, payload_bytes) =
        canonicalize_payload_entries_with_policy(request.path, SourcePayloadCollectionPolicy {
            is_skipping_git_dir: request.is_skipping_git_dir,
            is_chunking_large_files: request.allow_large_file_chunks,
            root_entry_allowlist: request.root_entry_allowlist,
            is_skipping_lock_vendor_table: request.skip_lock_vendor_table,
        })?;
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
    let (files, payload_bytes) = canonicalize_payload_entries_with_policy(path, SourcePayloadCollectionPolicy {
        is_skipping_git_dir: is_mantle_source,
        is_chunking_large_files: true,
        root_entry_allowlist: mantle_entries.as_deref(),
        is_skipping_lock_vendor_table: false,
    })?;
    let content_blake3 = digest_source_record_content(&record.kind, &record.metadata, &files)?;
    record.files = files;
    record.payload_bytes = payload_bytes;
    record.content_blake3 = content_blake3;
    assert!(record.store_path_attestation.is_none());
    assert!(!record.content_blake3.is_empty());
    Ok(())
}

fn canonicalize_fetch_payload_entries(
    path: &Path,
    is_skipping_git_dir: bool,
) -> Result<(Vec<SourceFileEntry>, u64), RunError> {
    canonicalize_payload_entries_with_policy(path, SourcePayloadCollectionPolicy {
        is_skipping_git_dir,
        is_chunking_large_files: true,
        root_entry_allowlist: None,
        is_skipping_lock_vendor_table: false,
    })
}

fn canonicalize_payload_entries_with_policy(
    path: &Path,
    policy: SourcePayloadCollectionPolicy<'_>,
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
    collect_source_entries(&relative_root, &root, policy, &mut collection)?;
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
    policy: SourcePayloadCollectionPolicy<'_>,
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
            let allowlist = (next_path == root).then_some(policy.root_entry_allowlist).flatten();
            let mut children = read_sorted_source_children(&next_path, policy.is_skipping_git_dir, allowlist)?;
            if policy.is_skipping_lock_vendor_table
                && next_path.strip_prefix(root).ok() == Some(Path::new("bootstrap/pins"))
            {
                children.retain(|path| path.file_name().is_none_or(|name| name != "cargo-shared-lock-hashes-v1"));
            }
            reserve_pending_source_paths(&mut pending_paths, children.len())?;
            pending_paths.extend(children.into_iter().rev());
            continue;
        }
        let files = source_file_entries(root, &next_path, &metadata, policy.is_chunking_large_files)?;
        for file in files {
            append_source_file_entry(collection, file)?;
        }
    }
    Err(RunError::Internal(format!("source entry walk exceeds {MAX_SOURCE_FILES_PER_RECORD} nodes")))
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
        blake3: Blake3Hex::from_bytes(digest.as_bytes()),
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
        )?]);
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
) -> Result<SourceFileEntry, RunError> {
    let size = u64::try_from(content.len())
        .map_err(|_| RunError::Internal(format!("source file {path} length does not fit in u64")))?;
    let digest = Blake3Hex::from_bytes(blake3::hash(&content).as_bytes());
    let (chunk_index, chunk_count) = chunk.map_or((None, None), |(index, count)| (Some(index), Some(count)));
    Ok(SourceFileEntry {
        path,
        file_type: SourceFileType::Regular,
        executable,
        size,
        content_hex: Some(HEXLOWER.encode(&content)),
        symlink_target: None,
        chunk_index,
        chunk_count,
        blake3: digest,
    })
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
        let chunk_len = usize::try_from(chunk_size)
            .map_err(|_| RunError::Internal(format!("source file chunk size overflow for {}", current.display())))?;
        let mut content = vec![0; chunk_len];
        input
            .read_exact(&mut content)
            .map_err(|err| RunError::Internal(format!("reading source file chunk {}: {err}", current.display())))?;
        entries.push(regular_source_file_entry_from_content(
            relative.clone(),
            is_executable(metadata),
            content,
            Some((chunk_index, chunk_count)),
        )?);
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
        SourceRecordKind::FixedUrl
        | SourceRecordKind::LocalPath
        | SourceRecordKind::VcsSnapshot
        | SourceRecordKind::PackageMirror
        | SourceRecordKind::BootstrapArchive
        | SourceRecordKind::ProofInput => None,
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
    let is_case_sensitive_paths = matches!(record.kind, SourceRecordKind::BootstrapArchive);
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
            if !is_exact_path && !is_case_sensitive_paths {
                return Err(RunError::Internal(format!("source record {} has a path case collision", record.identity)));
            }
        } else {
            if case_folded_paths.len() >= MAX_SOURCE_FILES_PER_RECORD {
                return Err(RunError::Internal(format!(
                    "source record {} exceeds {MAX_SOURCE_FILES_PER_RECORD} distinct paths",
                    record.identity
                )));
            }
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
    let is_executable_file = files[0].executable;
    let mut logical_size_bytes = 0u64;
    for (expected_index, file) in files.iter().enumerate() {
        let expected_index = u32::try_from(expected_index).map_err(|_| {
            RunError::Internal(format!("source record {} chunk index overflow for {path}", record.identity))
        })?;
        let is_final_chunk = expected_index.checked_add(1) == Some(chunk_count);
        let has_invalid_chunk_size = file.size == 0 || (!is_final_chunk && file.size != MAX_SOURCE_FILE_BYTES);
        if file.file_type != SourceFileType::Regular
            || file.chunk_index != Some(expected_index)
            || file.chunk_count != Some(chunk_count)
            || file.executable != is_executable_file
            || has_invalid_chunk_size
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
    let expected = Blake3Hex::from_bytes(blake3::hash(&content).as_bytes());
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
    let expected =
        Blake3Hex::from_bytes(blake3::hash(format!("symlink\0{}\0{target}", file.path).as_bytes()).as_bytes());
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

enum PreflightStoreRootCheck {
    Ready,
    Missing,
    Untrusted,
}

fn check_preflight_store_root_record(
    expected: &SourceRecord,
    stored_record: &SourceRecord,
    state_dir: &Path,
    store_prefix: &str,
    trust: Option<&SourceStoreTrust<'_>>,
) -> PreflightStoreRootCheck {
    if expected.kind != SourceRecordKind::ToolchainSourceRoot
        || expected.metadata.get(RECORD_METADATA_SOURCE_KIND_KEY).map(String::as_str) != Some("pre-existing-store-path")
    {
        return PreflightStoreRootCheck::Ready;
    }
    if let Some(attestation) = &stored_record.store_path_attestation {
        let Some(trust) = trust else {
            return PreflightStoreRootCheck::Untrusted;
        };
        match verify_signed_store_root(&attestation.logical_store_path, state_dir, store_prefix, trust) {
            Ok(observed) if observed == *attestation => PreflightStoreRootCheck::Ready,
            _ => PreflightStoreRootCheck::Untrusted,
        }
    } else if stored_record.files.is_empty() {
        PreflightStoreRootCheck::Missing
    } else {
        PreflightStoreRootCheck::Ready
    }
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
        match check_preflight_store_root_record(expected, stored_record, state_dir, &manifest.store_prefix, trust) {
            PreflightStoreRootCheck::Ready => {}
            PreflightStoreRootCheck::Missing => {
                missing_source_ids.push(expected.identity.clone());
                continue;
            }
            PreflightStoreRootCheck::Untrusted => {
                untrusted_source_ids.push(expected.identity.clone());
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
