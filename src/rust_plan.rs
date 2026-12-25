// machine-artifact-public: rust-plan.receipts
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use crunch_rust_cache::RustCache;
use crunch_rust_cache::RustCacheReport;
use crunch_rust_cache::shared::RustResultSource;
use crunch_rust_cache::shared::SharedPublicationObservation;
use crunch_rust_cache::shared::SharedPublishRequest;
use crunch_rust_cache::shared::SharedRestoreRequest;
use crunch_rust_cache::shared::SharedRustCachePolicy;
use crunch_rust_cache::shared::SharedRustCacheReport;
use crunch_rust_cache_core::LocalCachePolicy;
use crunch_rust_cache_core::RustArtifactIdentity;
use crunch_rust_cache_core::RustBuildFact;
use crunch_rust_cache_core::RustSemanticArgument;
use crunch_rust_cache_core::RustUnitAction;
use crunch_rust_cache_core::RustUnitActionInput;
use crunch_rust_cache_core::shared::RustResultProducerIdentity;
use crunch_rust_cache_core::shared::RustResultTrustPolicy;
use crunch_rustc_wrapper::waits as rust_waits;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

#[cfg(test)]
use crate::cargo_profile::BUILD_SCRIPT_DEBUG_ENV;
#[cfg(test)]
use crate::cargo_profile::BUILD_SCRIPT_NUM_JOBS_ENV;
#[cfg(test)]
use crate::cargo_profile::BUILD_SCRIPT_OPT_LEVEL_ENV;
use crate::cargo_profile::CargoBuildOverridePolicy;
use crate::cargo_profile::CargoProfilePolicy;
use crate::cargo_profile::CargoProfileSettings;
use crate::cargo_profile::build_override_environment_from_settings;
use crate::cargo_profile::profile_codegen_args;
use crate::cargo_profile::profile_metadata_material;
use crate::cargo_profile::resolve_build_override_policy;
use crate::cargo_profile::resolve_profile_policy;
use crate::cargo_profile::resolve_unit_profile_policy;
use crate::cargo_profile::validate_build_override_environment;
use crate::cargo_profile_manifest::CargoProfileTable;
use crate::cargo_profile_manifest::CargoProfileUnitRole;
use crate::cargo_profile_manifest::dependency_profile_non_claims;
use crate::cargo_profile_manifest::parse_profile_table;
use crate::cargo_profile_manifest::resolve_profile;
use crate::cargo_profile_manifest::select_command_profile;
use crate::cargo_profile_manifest::select_unit_profile;
use crate::errors::RunError;

mod build_scripts;
mod cache;
mod compiler_policy;
mod lowering;
mod package_planning;
mod receipts;
mod sources;
#[cfg(test)]
mod tests;
mod unit_graph;

pub(crate) use build_scripts::build_script_feature_environment;
pub(crate) use build_scripts::receipt_bound_c_compiler_route_from_cli_json;
pub(crate) use build_scripts::set_receipt_bound_c_compiler_route_override;
use build_scripts::*;
use cache::*;
pub(crate) use compiler_policy::rust_compiler_policy_selection;
use compiler_policy::*;
pub(crate) use lowering::deterministic_release_path_remaps;
pub(crate) use lowering::deterministic_release_path_remaps_with_c_compiler;
use lowering::*;
pub(crate) use package_planning::host_target_triple;
use package_planning::*;
pub(crate) use receipts::rust_unit_local_cache_selection;
use receipts::*;
use sources::*;
use unit_graph::*;

const NATIVE_WAIT_MAX_ATTEMPTS: usize = 256;

const RECEIPT_SCHEMA_VERSION: u32 = 1;
const RUST_UNIT_EXECUTION_RECEIPT_FILE: &str = ".mantle-rust-unit-execution.json";
const RUST_CACHE_OUTPUT_REUSE: &str = "existing-output-directory-reuse";
const RUST_CACHE_RESTORE_REBUILD_REASON: &str = "restored-local-castore-result";
const RUST_SHARED_CACHE_RESTORE_REBUILD_REASON: &str = "restored-shared-castore-result";
const RUST_CACHE_COMPILE_REBUILD_REASON: &str = "rebuilt-explicit-unit";
const RUST_CACHE_RECEIPT_REF_PREFIX: &str = "mantle-rust-receipt://blake3/";
const RUST_CACHE_EFFECTIVE_ENV_DIGEST_KEY: &str = "MANTLE_EFFECTIVE_CHILD_ENV_BLAKE3";
const RUST_CACHE_EFFECTIVE_ENV_DOMAIN: &[u8] = b"mantle-rust-effective-child-env-v1\0";
const DEFAULT_CARGO_PROFILE: &str = "dev";
const DEFAULT_RUST_EDITION: &str = "2015";
const PATH_SOURCE_DIGEST_ALGORITHM: &str = "blake3-tree-v1";
const CARGO_VENDOR_CHECKSUM_FILE_NAME: &str = ".cargo-checksum.json";
const CARGO_VENDOR_FILE_DIGEST_ALGORITHM: &str = "sha256";
const CARGO_VENDOR_PACKAGE_DIGEST_ALGORITHM: &str = "cargo-package-sha256";
const VENDOR_CHECKSUM_PLANNING_PATH: &str =
    "native_registry_source_planning.bind_declared_vendor_source.validate_vendor_checksum";
const VENDOR_CHECKSUM_READ_BUFFER_KIBIBYTES: usize = 8;
const PATH_SOURCE_DIGEST_SKIP_ANYWHERE: &[&str] = &[".agent", ".git", ".jj", ".pi", "target"];
const PATH_SOURCE_DIGEST_SKIP_AT_ROOT: &[&str] = &["cairn"];
const RUST_TOPOLOGY_TOOL_PATH_ENV: &str = "PATH";
const SNIX_BUILD_SANDBOX_SHELL_ENV: &str = "SNIX_BUILD_SANDBOX_SHELL";
const RUSTC_BOOTSTRAP_ENV: &str = "RUSTC_BOOTSTRAP";
const RUST_TOPOLOGY_COMPILE_ENV_ALLOWLIST: &[&str] = &[SNIX_BUILD_SANDBOX_SHELL_ENV, RUSTC_BOOTSTRAP_ENV];
const BUILD_SCRIPT_OUT_DIR_ENV: &str = "OUT_DIR";
const BUILD_SCRIPT_OUT_DIR_NAME: &str = "out-dir";
const BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV: &str = "CARGO_MANIFEST_DIR";
const BUILD_SCRIPT_CARGO_MANIFEST_LINKS_ENV: &str = "CARGO_MANIFEST_LINKS";
const BUILD_SCRIPT_CARGO_PKG_NAME_ENV: &str = "CARGO_PKG_NAME";
const CARGO_PKG_AUTHORS_ENV: &str = "CARGO_PKG_AUTHORS";
const CARGO_PKG_DESCRIPTION_ENV: &str = "CARGO_PKG_DESCRIPTION";
const CARGO_PKG_HOMEPAGE_ENV: &str = "CARGO_PKG_HOMEPAGE";
const CARGO_PKG_LICENSE_ENV: &str = "CARGO_PKG_LICENSE";
const CARGO_PKG_LICENSE_FILE_ENV: &str = "CARGO_PKG_LICENSE_FILE";
const CARGO_PKG_README_ENV: &str = "CARGO_PKG_README";
const CARGO_PKG_REPOSITORY_ENV: &str = "CARGO_PKG_REPOSITORY";
const CARGO_PKG_RUST_VERSION_ENV: &str = "CARGO_PKG_RUST_VERSION";
const CARGO_PKG_VERSION_ENV: &str = "CARGO_PKG_VERSION";
const CARGO_PKG_VERSION_MAJOR_ENV: &str = "CARGO_PKG_VERSION_MAJOR";
const CARGO_PKG_VERSION_MINOR_ENV: &str = "CARGO_PKG_VERSION_MINOR";
const CARGO_PKG_VERSION_PATCH_ENV: &str = "CARGO_PKG_VERSION_PATCH";
const CARGO_PKG_VERSION_PRE_ENV: &str = "CARGO_PKG_VERSION_PRE";
const BUILD_SCRIPT_RUSTC_ENV: &str = "RUSTC";
const BUILD_SCRIPT_HOST_ENV: &str = "HOST";
const BUILD_SCRIPT_TARGET_ENV: &str = "TARGET";
const BUILD_SCRIPT_PROFILE_ENV: &str = "PROFILE";
const RUST_UNIT_EXECUTION_KIND_ENV: &str = "MANTLE_RUST_UNIT_EXECUTION_KIND";
pub(crate) const RUST_TOPOLOGY_TOOLCHAIN_POLICY_DIGEST_ENV: &str = "MANTLE_RUST_TOOLCHAIN_POLICY_DIGEST_BLAKE3";
const TARGET_EXECUTION_KIND: &str = "target";
const HOST_EXECUTION_KIND: &str = "host";
const HOST_DEPENDENCY_EXECUTION_KIND: &str = "host-dependency";
const HOST_DEPENDENCY_CRATE_KIND: &str = "host-lib";
const HOST_DEPENDENCY_MODE: &str = "host-build";
pub(crate) const HOST_DEPENDENCY_UNIT_ID_SUFFIX: &str = ":host-dependency";
const PROFILE_BUILD_OVERRIDE_ENV: &str = "MANTLE_CARGO_PROFILE_BUILD_OVERRIDE";
const PROFILE_BUILD_OVERRIDE_DUAL_USE_ENV: &str = "MANTLE_CARGO_PROFILE_BUILD_OVERRIDE_DUAL_USE";
const PROFILE_POLICY_ENV: &str = "MANTLE_CARGO_PROFILE_POLICY";
const PROFILE_HOST_POLICY_ENV: &str = "MANTLE_CARGO_PROFILE_HOST_POLICY";
const PROFILE_DUAL_HOST_POLICY_ENV: &str = "MANTLE_CARGO_PROFILE_DUAL_HOST_POLICY";
const CARGO_PROFILE_RELEASE: &str = "release";
const CARGO_PROFILE_TEST: &str = "test";
const CARGO_PROFILE_BENCH: &str = "bench";
const CARGO_OPT_LEVEL_DEBUG: &str = "0";
const CARGO_OPT_LEVEL_RELEASE: &str = "3";
const CARGO_DEBUG_INFO_NONE: u8 = 0;
const CARGO_DEBUG_INFO_FULL: u8 = 2;
const CARGO_CODEGEN_UNITS_DEV: u16 = 256;
const CARGO_CODEGEN_UNITS_RELEASE: u16 = 16;
const PROFILE_CODEGEN_SETTING_COUNT: usize = 5;
const RUSTC_CODEGEN_ARGUMENT_PAIR_WIDTH: usize = 2;
const CARGO_DEBUG_TRUE: &str = "true";
const CARGO_DEBUG_FALSE: &str = "false";
const MANTLE_DETERMINISTIC_NUM_JOBS: &str = "1";
const CARGO_CFG_TARGET_ABI_ENV: &str = "CARGO_CFG_TARGET_ABI";
const CARGO_CFG_TARGET_ARCH_ENV: &str = "CARGO_CFG_TARGET_ARCH";
const CARGO_CFG_TARGET_ENDIAN_ENV: &str = "CARGO_CFG_TARGET_ENDIAN";
const CARGO_CFG_TARGET_ENV_ENV: &str = "CARGO_CFG_TARGET_ENV";
const CARGO_CFG_TARGET_FAMILY_ENV: &str = "CARGO_CFG_TARGET_FAMILY";
const CARGO_CFG_TARGET_FEATURE_ENV: &str = "CARGO_CFG_TARGET_FEATURE";
const CARGO_CFG_TARGET_OS_ENV: &str = "CARGO_CFG_TARGET_OS";
const CARGO_CFG_TARGET_POINTER_WIDTH_ENV: &str = "CARGO_CFG_TARGET_POINTER_WIDTH";
const CARGO_CFG_TARGET_VENDOR_ENV: &str = "CARGO_CFG_TARGET_VENDOR";
const CARGO_CFG_UNIX_ENV: &str = "CARGO_CFG_UNIX";
const CARGO_CFG_WINDOWS_ENV: &str = "CARGO_CFG_WINDOWS";
const BUILD_SCRIPT_DEP_ENV_PREFIX: &str = "DEP_";
const BUILD_SCRIPT_TARGET_NAME: &str = "build-script-build";
const BUILD_SCRIPT_MAIN_TARGET_NAME: &str = "build-script-main";
const BUILD_SCRIPT_BUILD_CRATE_NAME: &str = "build_script_build";
const BUILD_SCRIPT_MAIN_CRATE_NAME: &str = "build_script_main";
const UNIQUE_CANDIDATE_COUNT: usize = 1;
const PACKAGE_LINKS_ENV: &str = "MANTLE_PACKAGE_LINKS";
const RUSTC_CODEGEN_OPTION_FLAG: &str = "-C";
const RUSTC_CFG_FLAG: &str = "--cfg";
const RUSTC_EXTERN_FLAG: &str = "--extern";
const RUSTC_EXTERN_ARG_PAIR_WIDTH: usize = 2;
const NATIVE_LOCK_REACHABILITY_MAX_STEPS: usize = 8192;
const NATIVE_PACKAGE_MANIFEST_REACHABILITY_MAX_STEPS: usize = 4096;
const MAX_SOURCE_TREE_ENTRIES: usize = 1_000_000;
const MAX_VENDOR_SOURCE_FILE_KIBIBYTES: usize = 1_048_576;
const MAX_VENDOR_SOURCE_FILE_BYTES: usize = MAX_VENDOR_SOURCE_FILE_KIBIBYTES.saturating_mul(BYTES_PER_KIBIBYTE);
const INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS: usize = 8;
const MAX_RUST_OUTPUT_TREE_ENTRIES: usize = 1_000_000;
const RUSTC_LINK_SEARCH_FLAG: &str = "-L";
const RUSTC_DEPENDENCY_SEARCH_PREFIX: &str = "dependency=";
const RUSTC_CAP_LINTS_FLAG: &str = "--cap-lints";
const RUSTC_CAP_LINTS_ALLOW: &str = "allow";
const RUSTC_PROC_MACRO_EXTERN: &str = "proc_macro";
const RUSTC_LINK_LIB_KIND_STATIC: &str = "static";
const RUSTC_LINK_LIB_KIND_DYLIB: &str = "dylib";
const RUSTC_LINK_LIB_KIND_FRAMEWORK: &str = "framework";
const RUSTC_LINK_LIB_MODIFIER_ENABLE: char = '+';
const RUSTC_LINK_LIB_MODIFIER_DISABLE: char = '-';
const RUSTC_METADATA_ARG_PREFIX: &str = "metadata=";
const RUSTC_REMAP_PATH_PREFIX_FLAG: &str = "--remap-path-prefix";
const RUSTC_REMAP_SEPARATOR: char = '=';
const RUSTC_METADATA_HEX_CHARS: usize = 16;
const BLAKE3_HEX_CHARS: usize = 64;
const SAFE_PATH_COMPONENT_BYTES_MAX: usize = 192;
const PATH_COMPONENT_DIGEST_SEPARATOR_BYTES: usize = 1;
const CARGO_SHA256_HEX_CHARS: usize = BLAKE3_HEX_CHARS;
const BYTES_PER_KIBIBYTE: usize = 1024;
const CARGO_ORACLE_STDOUT_MAX_BYTES: usize = 64 * 1024 * BYTES_PER_KIBIBYTE;
const CARGO_ORACLE_STDERR_MAX_BYTES: usize = 1024 * BYTES_PER_KIBIBYTE;
const CARGO_VENDOR_CHECKSUM_READ_BUFFER_BYTES: usize =
    VENDOR_CHECKSUM_READ_BUFFER_KIBIBYTES.saturating_mul(BYTES_PER_KIBIBYTE);
const RUST_UNIT_REPLAY_EVIDENCE_MAX_KIBIBYTES: usize = 16;
const RUST_UNIT_REPLAY_EVIDENCE_MAX_JSON_BYTES: usize =
    RUST_UNIT_REPLAY_EVIDENCE_MAX_KIBIBYTES.saturating_mul(BYTES_PER_KIBIBYTE);
const RUST_UNIT_REPLAY_EVIDENCE_MAX_BOUNDARY_ITEMS: u32 =
    mantle_rust_plan_core::RUST_UNIT_REPLAY_EVIDENCE_MAX_BOUNDARY_ITEMS;
const _: () = {
    assert!(!TARGET_EXECUTION_KIND.is_empty());
    assert!(!HOST_EXECUTION_KIND.is_empty());
    assert!(!HOST_DEPENDENCY_EXECUTION_KIND.is_empty());
    assert!(!DEFAULT_CARGO_PROFILE.is_empty());
    assert!(!DEFAULT_RUST_EDITION.is_empty());
    assert!(!PATH_SOURCE_DIGEST_ALGORITHM.is_empty());
    assert!(!CARGO_REGISTRY_SOURCE_PREFIX.is_empty());
    assert!(!COMPILER_POLICY_DIGEST_PREFIX.is_empty());
    assert!(!RUST_UNIT_EXECUTION_RECEIPT_FILE.is_empty());
    assert!(!RUST_CACHE_EFFECTIVE_ENV_DOMAIN.is_empty());
};
const DETERMINISTIC_RELEASE_SOURCE_PREFIX: &str = "/mantle/release/source";
const DETERMINISTIC_RELEASE_EXECUTION_PREFIX: &str = "/mantle/release/execution";
const DETERMINISTIC_RELEASE_PROVIDER_C_TOOLCHAIN_PREFIX: &str = "/mantle/release/provider/c-toolchain";
const DETERMINISTIC_RELEASE_SANDBOX_SHELL: &str = "/mantle/release/provider/sandbox-shell";
const DETERMINISTIC_RELEASE_LINKER: &str = "cc";
const PROVIDER_BIN_DIR_NAME: &str = "bin";
const CFLAGS_ENV: &str = "CFLAGS";
const CXXFLAGS_ENV: &str = "CXXFLAGS";
const CPPFLAGS_ENV: &str = "CPPFLAGS";
const TARGET_CFLAGS_ENV: &str = "TARGET_CFLAGS";
const TARGET_CXXFLAGS_ENV: &str = "TARGET_CXXFLAGS";
const C_PREFIX_MAP_ENV_KEYS: &[&str] = &[
    CFLAGS_ENV,
    CXXFLAGS_ENV,
    CPPFLAGS_ENV,
    TARGET_CFLAGS_ENV,
    TARGET_CXXFLAGS_ENV,
];
const C_PREFIX_MAP_FLAG_PREFIXES: &[&str] = &["-ffile-prefix-map", "-fmacro-prefix-map", "-fdebug-prefix-map"];
const C_PREFIX_MAP_COMPILER_FAMILIES: &[&str] = &["clang", "gcc"];
const ENV_FLAG_SEPARATOR: char = ' ';
const ENV_FLAG_SEPARATOR_STR: &str = " ";
const REDACTED_DIAGNOSTIC_MAX_LINES: usize = 12;
const REDACTED_DIAGNOSTIC_TEMP_PATH: &str = mantle_rust_plan_core::REDACTED_DIAGNOSTIC_TEMP_PATH;
const CARGO_REGISTRY_SOURCE_PREFIX: &str = "registry+";
const CARGO_GIT_SOURCE_PREFIX: &str = "git+";
const REGISTRY_SOURCE_DIGEST_ALGORITHM: &str = "cargo-checksum-sha256";
const GIT_SOURCE_DIGEST_ALGORITHM: &str = "git-revision";
const COMPILER_POLICY_MODE_PLAIN: &str = "plain";
const COMPILER_POLICY_MODE_AUDIT: &str = "audit";
const COMPILER_POLICY_MODE_DENY: &str = "deny";
const COMPILER_POLICY_MODE_REQUIRED: &str = "required";
const COMPILER_POLICY_DIGEST_PREFIX: &str = "b3:";
const COMPILER_POLICY_ADAPTER_REPORT_ENV: &str = "MANTLE_COMPILER_POLICY_REPORT";
const COMPILER_POLICY_REPORT_DIR: &str = ".mantle-policy-reports";
const COMPILER_POLICY_STATUS_PASSED: &str = "passed";
const COMPILER_POLICY_STATUS_FAILED: &str = "failed";
const COMPILER_POLICY_STATUS_AUDIT_FAILED_OPEN: &str = "audit-failed-open";
const COMPILER_POLICY_STATUS_NOT_RUN: &str = "not-run";
const COMPILER_POLICY_STANDARDS_SCOPE_UNIT_SOURCE: &str = "rust-unit-source";
const COMPILER_POLICY_STANDARDS_STATUS_ARTIFACT_VERIFIED: &str = "policy-artifact-verified";
const COMPILER_POLICY_CLAIM_CONFIGURED_PROFILE: &str = "configured compiler-policy profile compliance only";
const COMPILER_POLICY_CLAIM_NO_COMPLIANCE: &str =
    "no compiler-policy compliance claim because policy execution did not pass";
const RUST_PLAN_STATUS_NOT_DEFAULT_PROJECT_BUILD: &str = "not-default-project-build";
const RUST_COMPATIBILITY_MATRIX_ID: &str = "representative-rust-compatibility-v1";
const RUST_COMPATIBILITY_MATRIX_PATH: &str = "examples/rust_compatibility_surface_matrix.ncl";
const COMPILER_POLICY_NON_CLAIMS: &[&str] = &[
    "program-correctness",
    "complete-fcis-proof",
    "general-safety",
    "absence-of-all-defects",
    "full-cargo-compatibility",
];
const AWS_LC_SYS_PACKAGE_NAME: &str = "aws-lc-sys";
const AWS_LC_MEMCMP_GUARD_BANNER: &str = "### COMPILER BUG DETECTED ###";
const AWS_LC_MEMCMP_GUARD_FUNCTION: &str = "memcmp";
const AWS_LC_MEMCMP_GUARD_BUG_ID: &str = "95189";
const UNSUPPORTED_COMPILER_GUARD_BLOCKER_CLASS: &str = "unsupported-compiler-guard";
const BUILD_SCRIPT_RUN_FAILED_BLOCKER_CLASS: &str = "build-script-run-failed";
static RECEIPT_BOUND_C_COMPILER_ROUTE_OVERRIDE: OnceLock<crate::source_toolchain_closure::ReceiptBoundCCompilerRoute> =
    OnceLock::new();

#[derive(Debug, Clone)]
pub(crate) struct RustPlanOptions {
    pub(crate) root: PathBuf,
    pub(crate) cargo: PathBuf,
    pub(crate) rustc: PathBuf,
    /// Compiler host, declared before planning; it is not the preparation host.
    pub(crate) host_triple: String,
    pub(crate) targets: Vec<String>,
    pub(crate) profile: String,
    pub(crate) profile_table: CargoProfileTable,
    pub(crate) workspace_members: BTreeSet<String>,
    pub(crate) features: Vec<String>,
    pub(crate) all_features: bool,
    pub(crate) no_default_features: bool,
    pub(crate) no_cargo_oracle: bool,
    pub(crate) deterministic_release_paths: bool,
    pub(crate) path_remaps: Vec<RustPathRemap>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RustPathRemap {
    pub(crate) from: String,
    pub(crate) to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanCargoModeSummary {
    pub(crate) no_cargo_oracle: bool,
    pub(crate) compatibility_class: String,
    pub(crate) project_build_status: String,
    pub(crate) compatibility_surface_matrix: RustPlanCompatibilitySurfaceMatrixSummary,
    pub(crate) blockers: Vec<String>,
    pub(crate) non_claims: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanCompatibilitySurfaceMatrixSummary {
    pub(crate) matrix_id: String,
    pub(crate) matrix_path: String,
    pub(crate) evidence_class: String,
    pub(crate) status: String,
    pub(crate) surface_ids: Vec<String>,
    pub(crate) blocker_classes: Vec<String>,
    pub(crate) non_claims: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanReceipt {
    pub(crate) schema_version: u32,
    pub(crate) cargo_mode: RustPlanCargoModeSummary,
    pub(crate) workspace_root: String,
    pub(crate) cargo_version: String,
    pub(crate) rustc_version_verbose: String,
    pub(crate) lockfile: LockfileIdentity,
    pub(crate) invocation: RustPlanInvocation,
    pub(crate) package_count: usize,
    pub(crate) packages: Vec<PackageSummary>,
    pub(crate) source_closure: SourceClosureSummary,
    pub(crate) native_registry_source_planning: NativeRegistrySourcePlanningSummary,
    pub(crate) native_git_source_planning: NativeGitSourcePlanningSummary,
    pub(crate) native_package_target_planning: NativePackageTargetPlanningSummary,
    pub(crate) native_unit_graph_planning: NativeUnitGraphPlanningSummary,
    pub(crate) native_host_unit_graph_planning: NativeHostUnitGraphPlanningSummary,
    pub(crate) unit_graph: UnitGraphSummary,
    pub(crate) unit_derivation_graph: UnitDerivationGraphSummary,
    pub(crate) receipt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct LockfileIdentity {
    pub(crate) path: String,
    pub(crate) blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanInvocation {
    pub(crate) profile: String,
    pub(crate) targets: Vec<String>,
    pub(crate) features: Vec<String>,
    pub(crate) all_features: bool,
    pub(crate) no_default_features: bool,
    #[serde(default = "serde_default_false", skip_serializing_if = "is_false")]
    pub(crate) deterministic_release_paths: bool,
    #[serde(default = "serde_default_empty_vec", skip_serializing_if = "Vec::is_empty")]
    pub(crate) path_remaps: Vec<RustPathRemap>,
}

fn insert_btree_entry_with_bound<K: Ord, V>(
    entries: &mut BTreeMap<K, V>,
    key: K,
    value: V,
    entry_bound: usize,
) -> Option<V> {
    debug_assert!(entries.len() <= entry_bound);
    debug_assert!(entries.contains_key(&key) || entries.len() < entry_bound);
    let previous = entries.insert(key, value);
    debug_assert!(entries.len() <= entry_bound);
    previous
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn serde_default_false() -> bool {
    false
}

fn serde_default_none<T>() -> Option<T> {
    None
}

fn serde_default_empty_vec<T>() -> Vec<T> {
    Vec::new()
}

fn serde_default_empty_btree_map<K, V>() -> BTreeMap<K, V> {
    BTreeMap::new()
}

fn serde_default_native_manifest_inherited_string() -> NativeManifestInheritedString {
    NativeManifestInheritedString {
        value: None,
        workspace: false,
    }
}

fn serde_default_native_workspace_package() -> NativeWorkspacePackage {
    NativeWorkspacePackage {
        version: None,
        edition: None,
        authors: None,
        description: None,
        homepage: None,
        license: None,
        license_file: None,
        readme: None,
        repository: None,
        rust_version: None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct PackageSummary {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) source: Option<String>,
    pub(crate) manifest_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SourceClosureSummary {
    pub(crate) source_count: usize,
    pub(crate) ready: bool,
    pub(crate) digest_blake3: String,
    pub(crate) sources: Vec<SourceInputSummary>,
    pub(crate) blockers: Vec<SourceClosureBlocker>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SourceInputSummary {
    pub(crate) package_id: String,
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) kind: SourceKind,
    pub(crate) source: Option<String>,
    pub(crate) manifest_path: String,
    pub(crate) lockfile_identity: Option<LockPackageIdentity>,
    pub(crate) resolved_revision: Option<String>,
    pub(crate) source_digest: SourceDigest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SourceKind {
    Path,
    Registry,
    Git,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LockPackageIdentity {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) source: Option<String>,
    pub(crate) checksum: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SourceDigest {
    pub(crate) algorithm: String,
    pub(crate) value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SourceClosureBlocker {
    pub(crate) package_id: String,
    pub(crate) class: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct NativeRegistrySourcePlanningSummary {
    pub(crate) ready: bool,
    pub(crate) comparison_status: String,
    pub(crate) lockfile_digest_blake3: String,
    pub(crate) digest_blake3: String,
    pub(crate) sources: Vec<NativeRegistrySourceSummary>,
    pub(crate) blockers: Vec<NativeRegistrySourceBlocker>,
    pub(crate) non_claims: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeRegistrySourceSummary {
    pub(crate) package_id: String,
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) source: String,
    pub(crate) source_class: String,
    pub(crate) checksum: String,
    pub(crate) vendor_root: String,
    pub(crate) manifest_path: String,
    pub(crate) source_digest: SourceDigest,
    pub(crate) lockfile_identity: LockPackageIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeRegistrySourceBlocker {
    pub(crate) package_id: Option<String>,
    pub(crate) class: String,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) planning_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) checksum_manifest_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) digest_algorithm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) digest_subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expected_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) actual_digest: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct NativeGitSourcePlanningSummary {
    pub(crate) ready: bool,
    pub(crate) comparison_status: String,
    pub(crate) lockfile_digest_blake3: String,
    pub(crate) source_closure_digest_blake3: String,
    pub(crate) digest_blake3: String,
    pub(crate) sources: Vec<NativeGitSourceSummary>,
    pub(crate) blockers: Vec<NativeGitSourceBlocker>,
    pub(crate) non_claims: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeGitSourceSummary {
    pub(crate) package_id: String,
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) source: String,
    pub(crate) source_class: String,
    pub(crate) resolved_revision: String,
    pub(crate) source_root: String,
    pub(crate) manifest_path: String,
    pub(crate) source_digest: SourceDigest,
    pub(crate) lockfile_identity: LockPackageIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeGitSourceBlocker {
    pub(crate) package_id: Option<String>,
    pub(crate) class: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct NativePackageTargetPlanningSummary {
    pub(crate) ready: bool,
    pub(crate) comparison_status: String,
    pub(crate) cargo_oracle_identity: String,
    pub(crate) digest_blake3: String,
    pub(crate) packages: Vec<NativePackagePlanningSummary>,
    pub(crate) blockers: Vec<NativePackagePlanningBlocker>,
    pub(crate) non_claims: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct NativePackagePlanningSummary {
    pub(crate) package_id: String,
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) manifest_path: String,
    pub(crate) links: Option<String>,
    pub(crate) cargo_package_env: BTreeMap<String, String>,
    pub(crate) selected_features: Vec<String>,
    pub(crate) targets: Vec<NativeTargetPlanningSummary>,
    pub(crate) path_dependencies: Vec<NativePathDependencySummary>,
    pub(crate) build_dependencies: Vec<NativePathDependencySummary>,
    pub(crate) dev_dependencies: Vec<NativePathDependencySummary>,
    pub(crate) target_cfg_dependencies: Vec<NativeTargetCfgDependencySummary>,
    pub(crate) workspace_dependencies: Vec<NativeWorkspaceDependencySummary>,
    pub(crate) source_digest: SourceDigest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeTargetPlanningSummary {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) crate_name: String,
    pub(crate) source_path: String,
    pub(crate) edition: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativePathDependencySummary {
    pub(crate) name: String,
    pub(crate) manifest_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeTargetCfgDependencySummary {
    pub(crate) cfg: String,
    pub(crate) active_target: String,
    pub(crate) decision: String,
    pub(crate) name: String,
    pub(crate) manifest_path: Option<String>,
    pub(crate) blocker_class: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeWorkspaceDependencySummary {
    pub(crate) workspace_root: String,
    pub(crate) member_package_id: String,
    pub(crate) dependency_key: String,
    pub(crate) inherited_package_name: String,
    pub(crate) inherited_features: Vec<String>,
    pub(crate) inherited_default_features: Option<bool>,
    pub(crate) decision: String,
    pub(crate) manifest_path: Option<String>,
    pub(crate) blocker_class: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativePackagePlanningBlocker {
    pub(crate) package_id: Option<String>,
    pub(crate) class: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct NativeUnitGraphPlanningSummary {
    pub(crate) ready: bool,
    pub(crate) comparison_status: String,
    pub(crate) cargo_unit_graph_oracle_digest: String,
    pub(crate) native_unit_graph_digest: String,
    pub(crate) oracle_comparison_digest: String,
    pub(crate) units: Vec<NativeRustUnitSummary>,
    pub(crate) blockers: Vec<NativeUnitGraphPlanningBlocker>,
    pub(crate) non_claims: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeRustUnitSummary {
    pub(crate) unit_id: String,
    pub(crate) package_id: String,
    pub(crate) package_name: String,
    pub(crate) package_links: Option<String>,
    pub(crate) package_root: String,
    pub(crate) cargo_package_env: BTreeMap<String, String>,
    pub(crate) target_name: String,
    pub(crate) target_kind: String,
    pub(crate) crate_name: String,
    pub(crate) source_path: String,
    pub(crate) edition: String,
    pub(crate) selected_features: Vec<String>,
    pub(crate) crate_types: Vec<String>,
    pub(crate) mode: String,
    pub(crate) profile: String,
    pub(crate) source_digest: SourceDigest,
    pub(crate) dependency_artifacts: Vec<RustDependencyArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeUnitGraphPlanningBlocker {
    pub(crate) unit_id: Option<String>,
    pub(crate) package_id: Option<String>,
    pub(crate) class: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct NativeHostUnitGraphPlanningSummary {
    pub(crate) ready: bool,
    pub(crate) comparison_status: String,
    pub(crate) cargo_host_oracle_digest: String,
    pub(crate) native_host_graph_digest: String,
    pub(crate) oracle_comparison_digest: String,
    pub(crate) host_units: Vec<NativeHostUnitSummary>,
    pub(crate) target_consumers: Vec<NativeHostTargetConsumerSummary>,
    pub(crate) blockers: Vec<NativeHostUnitGraphPlanningBlocker>,
    pub(crate) non_claims: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeHostUnitSummary {
    pub(crate) unit_id: String,
    pub(crate) package_id: String,
    pub(crate) package_name: String,
    pub(crate) package_links: Option<String>,
    pub(crate) package_root: String,
    pub(crate) cargo_package_env: BTreeMap<String, String>,
    pub(crate) target_name: String,
    pub(crate) target_kind: String,
    pub(crate) crate_name: String,
    pub(crate) source_path: String,
    pub(crate) edition: String,
    pub(crate) selected_features: Vec<String>,
    pub(crate) crate_types: Vec<String>,
    pub(crate) mode: String,
    pub(crate) profile: String,
    pub(crate) source_digest: SourceDigest,
    pub(crate) artifact: RustHostArtifact,
    pub(crate) dependency_artifacts: Vec<RustDependencyArtifact>,
    pub(crate) consumed_host_artifacts: Vec<RustHostArtifact>,
    pub(crate) metadata_dependencies: Vec<BuildScriptMetadataDependency>,
    pub(crate) generated_metadata: Option<BuildScriptMetadataSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeHostTargetConsumerSummary {
    pub(crate) unit_id: String,
    pub(crate) package_id: String,
    pub(crate) target_name: String,
    pub(crate) target_kind: String,
    pub(crate) consumed_host_artifacts: Vec<RustHostArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NativeHostUnitGraphPlanningBlocker {
    pub(crate) unit_id: Option<String>,
    pub(crate) package_id: Option<String>,
    pub(crate) class: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct UnitGraphSummary {
    pub(crate) unit_count: usize,
    pub(crate) root_count: usize,
    pub(crate) digest_blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct UnitDerivationGraphSummary {
    pub(crate) derivation_count: usize,
    pub(crate) host_unit_count: usize,
    pub(crate) host_artifact_count: usize,
    pub(crate) ready: bool,
    pub(crate) digest_blake3: String,
    pub(crate) derivations: Vec<RustUnitDerivationSummary>,
    pub(crate) blockers: Vec<UnitDerivationBlocker>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustUnitDerivationSummary {
    pub(crate) unit_id: String,
    pub(crate) package_id: String,
    pub(crate) target_name: String,
    pub(crate) target_kind: String,
    pub(crate) execution_kind: String,
    pub(crate) selected_triple: String,
    pub(crate) rustc_metadata_hash: String,
    pub(crate) crate_types: Vec<String>,
    pub(crate) mode: String,
    pub(crate) profile: String,
    pub(crate) source_digest: SourceDigest,
    pub(crate) dependency_artifacts: Vec<RustDependencyArtifact>,
    pub(crate) consumed_host_artifacts: Vec<RustHostArtifact>,
    pub(crate) metadata_dependencies: Vec<BuildScriptMetadataDependency>,
    pub(crate) generated_metadata: Option<BuildScriptMetadataSummary>,
    pub(crate) derivation: ReviewableRustDerivation,
    pub(crate) rustc_args_digest_blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RustDependencyArtifact {
    pub(crate) package_id: String,
    pub(crate) name: String,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) producer_unit_id: Option<String>,
    pub(crate) artifact: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RustHostArtifact {
    pub(crate) package_id: String,
    pub(crate) target_name: String,
    pub(crate) target_kind: String,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) producer_unit_id: Option<String>,
    pub(crate) artifact: String,
    pub(crate) metadata_digest_blake3: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct BuildScriptMetadataDependency {
    pub(crate) package_id: String,
    pub(crate) links: String,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) producer_unit_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct BuildScriptMetadataSummary {
    pub(crate) out_dir: String,
    pub(crate) rustc_cfg: Vec<String>,
    pub(crate) rustc_env: BTreeMap<String, String>,
    pub(crate) rustc_link_lib: Vec<String>,
    pub(crate) rustc_link_search: Vec<String>,
    pub(crate) rerun_if_changed: Vec<String>,
    pub(crate) metadata: BTreeMap<String, String>,
    pub(crate) digest_blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ReviewableRustDerivation {
    pub(crate) name: String,
    pub(crate) builder: String,
    pub(crate) system: String,
    pub(crate) args: Vec<String>,
    pub(crate) outputs: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) inputs: Vec<String>,
    pub(crate) addressing_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct UnitDerivationBlocker {
    pub(crate) unit_id: String,
    pub(crate) package_id: Option<String>,
    pub(crate) class: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RustCompilerPolicySelection {
    pub(crate) mode: RustCompilerPolicyMode,
    pub(crate) provider_manifest: Option<PathBuf>,
    pub(crate) expected_provider_manifest_digest: Option<String>,
}

impl Default for RustCompilerPolicySelection {
    fn default() -> Self {
        Self {
            mode: RustCompilerPolicyMode::Plain,
            provider_manifest: None,
            expected_provider_manifest_digest: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RustCompilerPolicyMode {
    Plain,
    Audit,
    Deny,
    Required,
}

impl RustCompilerPolicyMode {
    pub(crate) fn parse(value: &str) -> Result<Self, RunError> {
        match value {
            COMPILER_POLICY_MODE_PLAIN => Ok(Self::Plain),
            COMPILER_POLICY_MODE_AUDIT => Ok(Self::Audit),
            COMPILER_POLICY_MODE_DENY => Ok(Self::Deny),
            COMPILER_POLICY_MODE_REQUIRED => Ok(Self::Required),
            _ => Err(RunError::Internal(format!(
                "unsupported compiler-policy mode `{value}`; expected plain, audit, deny, or required"
            ))),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Plain => COMPILER_POLICY_MODE_PLAIN,
            Self::Audit => COMPILER_POLICY_MODE_AUDIT,
            Self::Deny => COMPILER_POLICY_MODE_DENY,
            Self::Required => COMPILER_POLICY_MODE_REQUIRED,
        }
    }

    fn is_plain(self) -> bool {
        self == Self::Plain
    }

    fn is_fail_closed(self) -> bool {
        matches!(self, Self::Deny | Self::Required)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RustUnitLocalCacheSelection {
    pub(crate) cache: Arc<RustCache>,
    pub(crate) policy: LocalCachePolicy,
    pub(crate) shared: Option<RustUnitSharedCacheSelection>,
    compiler_digest_blake3: String,
    toolchain_closure_digest_blake3: String,
    execution_platform_digest_blake3: String,
    sysroot: PathBuf,
}

impl RustUnitLocalCacheSelection {
    pub(crate) fn application_evidence(&self) -> mantle_application_contract::rust_operations::RustEvidence<'_> {
        mantle_application_contract::rust_operations::RustEvidence::LocalCache {
            reads: self.policy.reads_enabled,
            writes: self.policy.writes_enabled,
            toolchain_digest: &self.toolchain_closure_digest_blake3,
        }
    }
}

#[derive(Clone)]
pub(crate) struct RustUnitSharedCacheSelection {
    pub(crate) policy: SharedRustCachePolicy,
    pub(crate) trust_policy: RustResultTrustPolicy,
    pub(crate) sources: Vec<Arc<dyn RustResultSource>>,
    pub(crate) publication_source: Option<Arc<dyn RustResultSource>>,
    pub(crate) producer: RustResultProducerIdentity,
    pub(crate) signer_name: String,
    pub(crate) signing_key: Option<Arc<ed25519_dalek::SigningKey>>,
}

impl std::fmt::Debug for RustUnitSharedCacheSelection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RustUnitSharedCacheSelection")
            .field("policy", &self.policy)
            .field("trust_policy", &self.trust_policy.policy_id)
            .field("source_count", &self.sources.len())
            .field("publication_enabled", &self.publication_source.is_some())
            .field("producer", &self.producer)
            .field("signer_name", &self.signer_name)
            .field("signing_key", &self.signing_key.as_ref().map(|_| "redacted"))
            .finish()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RustUnitExecutionOptions {
    pub(crate) rustc: PathBuf,
    pub(crate) output_root: PathBuf,
    pub(crate) compiler_policy: RustCompilerPolicySelection,
    pub(crate) local_cache: Option<RustUnitLocalCacheSelection>,
    /// Runtime-only observations; never included in derivation or receipt preimages.
    pub(crate) wait_diagnostics: Option<Arc<Mutex<NativeWaitRuntime>>>,
}

/// Invocation-local observation state. Nothing here is serialized into execution evidence.
pub(crate) struct NativeWaitRuntime {
    collector: Option<rust_waits::NativeWaitCollector>,
    compiler_path: PathBuf,
    compiler_content: rust_waits::Digest,
    sampler: Option<rust_waits::ProcessTreeSampler>,
    units: BTreeMap<String, rust_waits::Digest>,
    attempts: BTreeMap<String, rust_waits::Digest>,
    previous: BTreeMap<String, rust_waits::Digest>,
}

impl std::fmt::Debug for NativeWaitRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("NativeWaitRuntime").finish_non_exhaustive()
    }
}

impl NativeWaitRuntime {
    pub(crate) fn start(options: &rust_waits::RuntimeOptions, rustc: &Path) -> Result<Self, RunError> {
        if options.wrapper.is_some() {
            return Err(RunError::Build("native Rust wait diagnostics do not accept a Cargo wrapper".into()));
        }
        let compiler_content = native_wait_compiler_content(rustc)?;
        crunch_rustc_wrapper::observed_process::private_dir(&options.directory)
            .map_err(|error| RunError::Build(format!("creating private Rust wait directory: {error}")))?;
        let mut nonce = [0u8; 32];
        fs::File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut nonce))
            .map_err(|error| RunError::Internal(format!("creating Rust wait invocation: {error}")))?;
        let invocation = rust_waits::Digest::from_slice(&nonce);
        let clock = wait_digest("native-clock", &nonce)?;
        let collector = rust_waits::NativeWaitCollector::start(&options.directory, invocation, clock)
            .map_err(|error| RunError::Build(format!("starting native Rust wait collector: {error}")))?;
        Ok(Self {
            collector: Some(collector),
            compiler_path: rustc.to_path_buf(),
            compiler_content,
            sampler: Some(rust_waits::ProcessTreeSampler::new(std::process::id())),
            units: BTreeMap::new(),
            attempts: BTreeMap::new(),
            previous: BTreeMap::new(),
        })
    }

    fn sample(&mut self) {
        if let Some(collector) = &mut self.collector {
            collector.drain_native_frames();
        }
        if let (Some(collector), Some(sampler)) = (&self.collector, &mut self.sampler) {
            sampler.sample(collector.offset_ns());
        }
    }

    pub(crate) fn finish(&mut self, outcome: rust_waits::RunOutcome) -> Option<rust_waits::DiagnosticOutcome> {
        self.sample();
        let mut collector = self.collector.take()?;
        if let Some(sampler) = self.sampler.take() {
            let mut resources = sampler.finish(collector.offset_ns());
            resources.scope = "native_cli_process_tree".into();
            collector.set_resources(resources);
        }
        Some(collector.finish(outcome))
    }

    fn attempt(
        &mut self,
        effect: &mantle_rust_plan_core::ResolvedUnitEffect,
        unit: &RustUnitDerivationSummary,
    ) -> Option<rust_waits::Digest> {
        if effect.facts.role != mantle_rust_plan_core::ProcessEffectRole::RustCompiler {
            return None;
        }
        if let Some(id) = self.attempts.get(effect.resolved_blake3.as_str()) {
            return Some(id.clone());
        }
        let result = self.register_attempt(effect, unit);
        match result {
            Ok(id) => Some(id),
            Err(_) => {
                if let Some(collector) = &mut self.collector {
                    collector.observation_lost();
                }
                None
            }
        }
    }

    fn register_attempt(
        &mut self,
        effect: &mantle_rust_plan_core::ResolvedUnitEffect,
        unit: &RustUnitDerivationSummary,
    ) -> Result<rust_waits::Digest, RunError> {
        if effect.facts.unit_id.0 != unit.unit_id || self.attempts.len() >= NATIVE_WAIT_MAX_ATTEMPTS {
            return Err(RunError::Internal("native wait attempt is outside admitted bounds".into()));
        }
        let facts = native_wait_unit(unit, effect, &self.units, &self.compiler_content)?;
        let collector = self
            .collector
            .as_mut()
            .ok_or_else(|| RunError::Internal("native wait collector already finished".into()))?;
        let unit_id = collector
            .register_unit(facts)
            .map_err(|error| RunError::Internal(format!("registering native wait unit: {error:?}")))?;
        let prior = if effect.facts.prior_attempt_identity.is_some() {
            self.previous.get(&unit.unit_id).cloned()
        } else {
            None
        };
        let role = if unit.execution_kind == TARGET_EXECUTION_KIND {
            rust_waits::ProcessRole::TargetCompiler
        } else {
            rust_waits::ProcessRole::HostCompiler
        };
        let attempt = rust_waits::Attempt {
            id: rust_waits::Digest::from_slice(b"unassigned"),
            invocation: collector.invocation().clone(),
            clock: collector.clock().clone(),
            unit: Some(unit_id.clone()),
            role,
            number: effect
                .facts
                .attempt
                .checked_add(1)
                .ok_or_else(|| RunError::Internal("native wait attempt ordinal overflow".into()))?,
            resolved_process: wait_digest("resolved-process", &(&effect.resolved_blake3, &self.compiler_content))?,
            prior,
            unmapped: None,
        };
        let id = collector
            .register_attempt(attempt)
            .map_err(|error| RunError::Internal(format!("registering native wait attempt: {error:?}")))?;
        self.units.insert(unit.unit_id.clone(), unit_id);
        self.previous.insert(unit.unit_id.clone(), id.clone());
        self.attempts.insert(effect.resolved_blake3.as_str().to_string(), id.clone());
        // The serial adapter requests work only after admitted producer observations exist.
        // No actual ready queue or live prerequisite readiness boundary is exposed here.
        collector.observe(&id, rust_waits::EventKind::Requested {
            prerequisites: Vec::new(),
        });
        Ok(id)
    }

    fn cache_restored(
        &mut self,
        effect: &mantle_rust_plan_core::ResolvedUnitEffect,
        unit: &RustUnitDerivationSummary,
        receipt: &RustUnitExecutionReceipt,
    ) {
        if let Some(id) = self.attempt(effect, unit) {
            match wait_digest("cache-receipt", receipt) {
                Ok(receipt) => self.collector.as_mut().expect("native collector").cache_restored(&id, receipt),
                Err(_) => self.collector.as_mut().expect("native collector").observation_lost(),
            }
        }
    }
}

fn wait_digest<T: Serialize>(domain: &str, value: &T) -> Result<rust_waits::Digest, RunError> {
    serde_json::to_vec(&(domain, value))
        .map(|bytes| rust_waits::Digest::from_slice(&bytes))
        .map_err(|error| RunError::Internal(format!("encoding native wait identity: {error}")))
}

fn native_wait_compiler_content(rustc: &Path) -> Result<rust_waits::Digest, RunError> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;
    const MAX_COMPILER_BYTES: u64 = 512 * 1024 * 1024;
    if !rustc.is_absolute() {
        return Err(RunError::Build("native wait diagnostics require an explicit absolute rustc executable".into()));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(rustc)
        .map_err(|error| RunError::Build(format!("opening selected native compiler: {error}")))?;
    let metadata = file
        .metadata()
        .map_err(|error| RunError::Build(format!("reading selected native compiler metadata: {error}")))?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 || metadata.len() > MAX_COMPILER_BYTES {
        return Err(RunError::Build("native wait compiler must be a regular executable no larger than 512 MiB".into()));
    }
    let mut input = file.take(MAX_COMPILER_BYTES + 1);
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        let count = input
            .read(&mut buffer)
            .map_err(|error| RunError::Build(format!("hashing selected native compiler: {error}")))?;
        if count == 0 {
            break;
        }
        bytes += count as u64;
        if bytes > MAX_COMPILER_BYTES {
            return Err(RunError::Build("native wait compiler grew beyond its content bound".into()));
        }
        hasher.update(&buffer[..count]);
    }
    wait_digest("native-compiler-content", hasher.finalize().as_bytes())
}

fn native_wait_unit(
    unit: &RustUnitDerivationSummary,
    effect: &mantle_rust_plan_core::ResolvedUnitEffect,
    registered: &BTreeMap<String, rust_waits::Digest>,
    compiler_content: &rust_waits::Digest,
) -> Result<rust_waits::UnitIdentity, RunError> {
    if effect.facts.dependency_observations.len() > rust_waits::MAX_PREREQUISITES
        || unit.derivation.args.windows(2).filter(|pair| pair[0] == RUSTC_CFG_FLAG).count()
            > rust_waits::MAX_PREREQUISITES
    {
        return Err(RunError::Internal("native wait unit exceeds diagnostic identity bounds".into()));
    }
    let mut features = rust_cache_features(&unit.derivation.args)
        .iter()
        .map(|feature| wait_digest("feature", feature))
        .collect::<Result<Vec<_>, _>>()?;
    features.sort();
    features.dedup();
    let mut dependencies = Vec::new();
    for producer in &effect.facts.dependency_observations {
        let id = registered
            .get(&producer.producer_unit_id.0)
            .ok_or_else(|| RunError::Internal("native wait producer association unavailable".into()))?;
        let role = if unit
            .consumed_host_artifacts
            .iter()
            .any(|artifact| artifact.producer_unit_id.as_ref() == Some(&producer.producer_unit_id.0))
        {
            rust_waits::ArtifactRole::HostExecutable
        } else if unit
            .metadata_dependencies
            .iter()
            .any(|metadata| metadata.producer_unit_id.as_ref() == Some(&producer.producer_unit_id.0))
        {
            rust_waits::ArtifactRole::CompletionObserved
        } else {
            rust_waits::ArtifactRole::Linkable
        };
        dependencies.push(rust_waits::Dependency { unit: id.clone(), role });
    }
    Ok(rust_waits::UnitIdentity {
        package: wait_digest("package", &unit.package_id)?,
        source: wait_digest("source", &unit.source_digest)?,
        target: wait_digest("selected-unit-target", &(&unit.unit_id, &unit.target_name))?,
        target_kind: wait_digest("target-kind", &unit.target_kind)?,
        host: wait_digest(
            "host",
            &unit
                .derivation
                .env
                .get(BUILD_SCRIPT_HOST_ENV)
                .ok_or_else(|| RunError::Internal("native wait compiler host is not declared".into()))?,
        )?,
        target_triple: wait_digest("target-triple", &unit.selected_triple)?,
        role: if unit.execution_kind == TARGET_EXECUTION_KIND {
            rust_waits::ProcessRole::TargetCompiler
        } else {
            rust_waits::ProcessRole::HostCompiler
        },
        features,
        profile: wait_digest("profile", &unit.profile)?,
        mode: wait_digest("mode", &unit.mode)?,
        compiler: wait_digest("toolchain", &(&effect.facts.toolchain_identity, compiler_content))?,
        arguments: wait_digest("semantic-arguments", &unit.rustc_args_digest_blake3)?,
        inputs: wait_digest("inputs", &unit.derivation.inputs)?,
        dependencies,
    })
}

fn request_native_wait_attempt(
    options: &RustUnitExecutionOptions,
    effect: &mantle_rust_plan_core::ResolvedUnitEffect,
    unit: &RustUnitDerivationSummary,
) {
    if let Some(runtime) = &options.wait_diagnostics {
        let mut runtime = runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = runtime.attempt(effect, unit);
    }
}

fn record_native_wait_cache(
    options: &RustUnitExecutionOptions,
    effect: &mantle_rust_plan_core::ResolvedUnitEffect,
    unit: &RustUnitDerivationSummary,
    receipt: &RustUnitExecutionReceipt,
) {
    if let Some(runtime) = &options.wait_diagnostics {
        let mut runtime = runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        runtime.cache_restored(effect, unit, receipt);
    }
}

fn observed_native_output(
    mut command: Command,
    effect: &mantle_rust_plan_core::ResolvedUnitEffect,
    unit: &RustUnitDerivationSummary,
    runtime: &Arc<Mutex<NativeWaitRuntime>>,
) -> std::io::Result<std::process::Output> {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use crunch_rustc_wrapper::observed_process::ProcessEvent;
    let attempt = runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner).attempt(effect, unit);
    if let Some(id) = &attempt {
        let mut runtime = runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(collector) = &mut runtime.collector {
            collector.observe(id, rust_waits::EventKind::Dispatched);
        }
    }
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Same command, environment, pipes and wait/drain contract as Command::output.
    // No fixture supervisor deadlines, resource limits or stream truncation are introduced.
    let child = command.spawn()?;
    {
        let mut runtime = runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(collector) = &mut runtime.collector {
            collector.process_event(attempt.as_ref(), ProcessEvent::Spawned(child.id()));
        }
        runtime.sample();
    }
    let stopped = AtomicBool::new(false);
    let output = std::thread::scope(|scope| {
        let sampling = std::thread::Builder::new().spawn_scoped(scope, || {
            while !stopped.load(Ordering::Acquire) {
                runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner).sample();
                std::thread::park_timeout(std::time::Duration::from_millis(100));
            }
        });
        let output = child.wait_with_output();
        stopped.store(true, Ordering::Release);
        let sampled = match sampling {
            Ok(sampling) => {
                sampling.thread().unpark();
                sampling.join().is_ok()
            }
            Err(_) => false,
        };
        if !sampled {
            let mut runtime = runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(collector) = &mut runtime.collector {
                collector.observation_lost();
            }
        }
        output
    });
    let mut runtime = runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    runtime.sample();
    if let Some(collector) = &mut runtime.collector {
        match &output {
            Ok(output) => {
                collector.process_event(attempt.as_ref(), ProcessEvent::Exited {
                    code: output.status.code(),
                    signal: output.status.signal(),
                    timeout: false,
                });
                // wait_with_output reaped the direct child and drained its pipes. It does
                // not prove that every descendant was reaped: keep tree lifetime censored.
                if let Some(id) = &attempt {
                    collector.reaped(id);
                }
            }
            Err(_) => collector.observation_lost(),
        }
    }
    output
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustCompilerPolicyExecutionReceipt {
    pub(crate) identity: RustCompilerPolicyIdentity,
    pub(crate) invocation_status: String,
    pub(crate) compliance_claim: String,
    pub(crate) non_claims: Vec<String>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) standards_gate: Option<RustCompilerPolicyStandardsGateReceipt>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) waiver_summary: Option<RustCompilerPolicyWaiverSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustCompilerPolicyIdentity {
    pub(crate) mode: String,
    pub(crate) provider: String,
    pub(crate) profile: String,
    pub(crate) adapter_kind: String,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) provider_manifest_digest_blake3: Option<String>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) driver_digest_blake3: Option<String>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) lint_library_digest_blake3: Option<String>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) config_digest_blake3: Option<String>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) standards_policy_digest_blake3: Option<String>,
    pub(crate) adapter_executable: String,
    pub(crate) adapter_environment_digest_blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustCompilerPolicyStandardsGateReceipt {
    pub(crate) scope: String,
    pub(crate) policy_digest_blake3: String,
    pub(crate) status: String,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) waiver_summary: Option<RustCompilerPolicyWaiverSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustCompilerPolicyWaiverSummary {
    pub(crate) count: u32,
    pub(crate) policies: Vec<String>,
    pub(crate) entries_digest_blake3: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RustCompilerPolicyProviderManifest {
    provider: String,
    profile: String,
    adapter_kind: String,
    compatible_rustc: RustCompilerPolicyManifestRustcIdentity,
    driver: RustCompilerPolicyManifestArtifact,
    lint_library: RustCompilerPolicyManifestArtifact,
    config: RustCompilerPolicyManifestArtifact,
    #[serde(default = "serde_default_none")]
    standards_policy: Option<RustCompilerPolicyManifestArtifact>,
    #[serde(default = "serde_default_empty_btree_map")]
    required_environment: BTreeMap<String, String>,
    #[serde(default = "serde_default_empty_vec")]
    claims: Vec<String>,
    #[serde(default = "serde_default_empty_vec")]
    non_claims: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RustCompilerPolicyManifestRustcIdentity {
    #[serde(default = "serde_default_none")]
    executable_blake3: Option<String>,
    version_verbose: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RustCompilerPolicyManifestArtifact {
    path: String,
    blake3: String,
}

#[derive(Debug, Clone)]
struct RustCompilerPolicyInvocation {
    executable: PathBuf,
    environment: BTreeMap<String, String>,
    report_path: PathBuf,
    receipt: RustCompilerPolicyExecutionReceipt,
}

#[derive(Debug, Clone, Deserialize)]
struct RustCompilerPolicyAdapterReport {
    #[serde(default = "serde_default_none")]
    waiver_summary: Option<RustCompilerPolicyWaiverSummary>,
    #[serde(default = "serde_default_none")]
    standards_gate: Option<RustCompilerPolicyStandardsGateReceipt>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustConsumedArtifactRoleEvidence {
    pub(crate) package_id: String,
    pub(crate) name: String,
    pub(crate) producer_unit_id: Option<String>,
    pub(crate) role: String,
    pub(crate) selected_triple: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustUnitExecutionReceipt {
    pub(crate) schema_version: u32,
    pub(crate) unit_id: String,
    pub(crate) package_id: String,
    pub(crate) target_name: String,
    pub(crate) target_kind: String,
    pub(crate) execution_kind: String,
    pub(crate) selected_triple: String,
    pub(crate) rustc_metadata_hash: String,
    pub(crate) toolchain_policy_digest_blake3: String,
    pub(crate) artifact_identity_digest_blake3: String,
    pub(crate) consumed_artifact_roles: Vec<RustConsumedArtifactRoleEvidence>,
    pub(crate) execution_status: String,
    pub(crate) rebuild_reason: String,
    pub(crate) source_digest: SourceDigest,
    pub(crate) toolchain: RustToolchainIdentity,
    pub(crate) rustc_args_digest_blake3: String,
    pub(crate) environment_digest_blake3: String,
    pub(crate) declared_outputs: Vec<String>,
    pub(crate) dependency_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(crate) host_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(crate) output_artifact_digests: Vec<RustExecutionArtifactDigest>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) local_cache: Option<RustCacheReport>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) shared_cache: Option<SharedRustCacheReport>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) compiler_policy: Option<RustCompilerPolicyExecutionReceipt>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) profile_policy: Option<CargoProfilePolicy>,
    pub(crate) blocker: Option<RustUnitExecutionBlocker>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) diagnostic_context: Option<RustUnitDiagnosticContext>,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) replay_evidence: Option<RustUnitReplayEvidence>,
    pub(crate) receipt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustUnitDiagnosticContext {
    pub(crate) unit_id: String,
    pub(crate) package_id: String,
    pub(crate) target_name: String,
    pub(crate) target_kind: String,
    pub(crate) execution_kind: String,
    pub(crate) selected_triple: String,
    pub(crate) blocker_class: String,
    pub(crate) artifact_roles: Vec<RustConsumedArtifactRoleEvidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustUnitReplayEvidence {
    pub(crate) schema_version: u32,
    pub(crate) unit_id: String,
    pub(crate) package_id: String,
    pub(crate) target_name: String,
    pub(crate) target_kind: String,
    pub(crate) execution_kind: String,
    pub(crate) selected_triple: String,
    pub(crate) rustc_metadata_hash: String,
    pub(crate) source_digest: SourceDigest,
    pub(crate) rustc_args_digest_blake3: String,
    pub(crate) environment_digest_blake3: String,
    pub(crate) toolchain_policy_digest_blake3: String,
    pub(crate) artifact_identity_digest_blake3: String,
    pub(crate) declared_output_count: u32,
    pub(crate) dependency_artifact_count: u32,
    pub(crate) host_artifact_count: u32,
    pub(crate) output_artifact_count: u32,
    pub(crate) consumed_artifact_role_count: u32,
    pub(crate) declared_outputs_digest_blake3: String,
    pub(crate) dependency_artifacts_digest_blake3: String,
    pub(crate) host_artifacts_digest_blake3: String,
    pub(crate) output_artifacts_digest_blake3: String,
    pub(crate) consumed_artifact_roles_digest_blake3: String,
    pub(crate) blocker_class: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustUnitDependencyChainExecutionReceipt {
    pub(crate) schema_version: u32,
    pub(crate) execution_status: String,
    pub(crate) claim: String,
    pub(crate) unit_executions: Vec<RustUnitExecutionReceipt>,
    pub(crate) blocker: Option<RustUnitExecutionBlocker>,
    pub(crate) receipt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustUnitTargetTopologyExecutionReceipt {
    pub(crate) schema_version: u32,
    pub(crate) execution_status: String,
    pub(crate) claim: String,
    pub(crate) unit_executions: Vec<RustUnitExecutionReceipt>,
    pub(crate) blocker: Option<RustUnitExecutionBlocker>,
    pub(crate) receipt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustUnitHostArtifactTopologyExecutionReceipt {
    pub(crate) schema_version: u32,
    pub(crate) execution_status: String,
    pub(crate) claim: String,
    pub(crate) unit_executions: Vec<RustUnitExecutionReceipt>,
    pub(crate) build_script_metadata_runs: Vec<BuildScriptMetadataRunReceipt>,
    pub(crate) blocker: Option<RustUnitExecutionBlocker>,
    pub(crate) receipt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustUnitTopologyExecutionReceipt {
    pub(crate) schema_version: u32,
    pub(crate) execution_status: String,
    pub(crate) claim: String,
    pub(crate) unit_executions: Vec<RustUnitExecutionReceipt>,
    pub(crate) build_script_metadata_runs: Vec<BuildScriptMetadataRunReceipt>,
    pub(crate) blocker: Option<RustUnitExecutionBlocker>,
    pub(crate) receipt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustDevDependencyTestTopologyExecutionReceipt {
    pub(crate) schema_version: u32,
    pub(crate) execution_status: String,
    pub(crate) claim: String,
    pub(crate) package_id: Option<String>,
    pub(crate) test_target: Option<String>,
    pub(crate) dev_dependency_packages: Vec<String>,
    pub(crate) unit_executions: Vec<RustUnitExecutionReceipt>,
    pub(crate) blocker: Option<RustUnitExecutionBlocker>,
    pub(crate) receipt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustWorkspaceDependencyTopologyExecutionReceipt {
    pub(crate) schema_version: u32,
    pub(crate) execution_status: String,
    pub(crate) claim: String,
    pub(crate) workspace_root: Option<String>,
    pub(crate) member_package_id: Option<String>,
    pub(crate) inherited_dependency_packages: Vec<String>,
    pub(crate) unit_executions: Vec<RustUnitExecutionReceipt>,
    pub(crate) blocker: Option<RustUnitExecutionBlocker>,
    pub(crate) receipt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPatchSourceTopologyExecutionReceipt {
    pub(crate) schema_version: u32,
    pub(crate) execution_status: String,
    pub(crate) claim: String,
    pub(crate) consumer_package_id: Option<String>,
    pub(crate) patch_source_packages: Vec<String>,
    pub(crate) unit_executions: Vec<RustUnitExecutionReceipt>,
    pub(crate) blocker: Option<RustUnitExecutionBlocker>,
    pub(crate) receipt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct BuildScriptMetadataRunReceipt {
    pub(crate) schema_version: u32,
    pub(crate) unit_id: String,
    pub(crate) package_id: String,
    pub(crate) target_name: String,
    pub(crate) execution_status: String,
    pub(crate) out_dir: String,
    pub(crate) rustc_cfg: Vec<String>,
    pub(crate) rustc_env: BTreeMap<String, String>,
    pub(crate) rustc_link_lib: Vec<String>,
    pub(crate) rustc_link_search: Vec<String>,
    pub(crate) rerun_if_changed: Vec<String>,
    pub(crate) metadata: BTreeMap<String, String>,
    pub(crate) out_dir_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(crate) stdout_digest_blake3: String,
    pub(crate) metadata_digest_blake3: String,
    #[serde(default = "serde_default_none", skip_serializing_if = "Option::is_none")]
    pub(crate) selected_c_compiler: Option<crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>,
    pub(crate) blocker: Option<RustUnitExecutionBlocker>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustToolchainIdentity {
    pub(crate) tool: String,
    pub(crate) version_verbose: String,
    pub(crate) version_digest_blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustExecutionArtifactDigest {
    pub(crate) path: String,
    pub(crate) blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustUnitExecutionBlocker {
    pub(crate) class: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanExecutionReceipt {
    pub(crate) rust_plan: RustPlanReceipt,
    pub(crate) unit_execution: RustUnitExecutionReceipt,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanDependencyChainExecutionReceipt {
    pub(crate) rust_plan: RustPlanReceipt,
    pub(crate) dependency_chain_execution: RustUnitDependencyChainExecutionReceipt,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanTargetTopologyExecutionReceipt {
    pub(crate) rust_plan: RustPlanReceipt,
    pub(crate) target_topology_execution: RustUnitTargetTopologyExecutionReceipt,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanHostArtifactTopologyExecutionReceipt {
    pub(crate) rust_plan: RustPlanReceipt,
    pub(crate) host_artifact_topology_execution: RustUnitHostArtifactTopologyExecutionReceipt,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanTopologyExecutionReceipt {
    pub(crate) rust_plan: RustPlanReceipt,
    pub(crate) topology_execution: RustUnitTopologyExecutionReceipt,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanDevDependencyTestTopologyExecutionReceipt {
    pub(crate) rust_plan: RustPlanReceipt,
    pub(crate) native_rust_dev_dependency_test_topology_execution: RustDevDependencyTestTopologyExecutionReceipt,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanWorkspaceDependencyTopologyExecutionReceipt {
    pub(crate) rust_plan: RustPlanReceipt,
    pub(crate) native_registry_workspace_dependency_topology_execution: RustWorkspaceDependencyTopologyExecutionReceipt,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RustPlanPatchSourceTopologyExecutionReceipt {
    pub(crate) rust_plan: RustPlanReceipt,
    pub(crate) native_registry_patch_source_topology_execution: RustPatchSourceTopologyExecutionReceipt,
}

#[derive(Debug, Clone)]
struct CargoOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    status_code: i32,
}

#[cfg(test)]
struct FixedOracle {
    cargo_version: CargoOutput,
    rustc_version: CargoOutput,
    metadata: CargoOutput,
    unit_graph: CargoOutput,
}

enum CaptureProcessSource<'a> {
    Process(std::marker::PhantomData<&'a ()>),
    #[cfg(test)]
    Fixed(&'a FixedOracle),
}

impl CaptureProcessSource<'_> {
    fn run_cargo(&self, root: &Path, cargo: &Path, args: &[String]) -> Result<CargoOutput, RunError> {
        match self {
            Self::Process(_) => ProcessCargoOracle.run_cargo(root, cargo, args),
            #[cfg(test)]
            Self::Fixed(fixture) => {
                if args.first().map(String::as_str) == Some("metadata") {
                    Ok(fixture.metadata.clone())
                } else {
                    Ok(fixture.unit_graph.clone())
                }
            }
        }
    }

    fn run_tool_version(&self, tool: &Path, args: &[&str]) -> Result<CargoOutput, RunError> {
        match self {
            Self::Process(_) => ProcessCargoOracle.run_tool_version(tool, args),
            #[cfg(test)]
            Self::Fixed(fixture) => {
                if tool.file_name() == Some(std::ffi::OsStr::new("rustc")) {
                    Ok(fixture.rustc_version.clone())
                } else {
                    Ok(fixture.cargo_version.clone())
                }
            }
        }
    }
}

struct ProcessCargoOracle;

impl ProcessCargoOracle {
    fn run_cargo(&self, root: &Path, cargo: &Path, args: &[String]) -> Result<CargoOutput, RunError> {
        let mut command = Command::new(cargo);
        command.args(args).current_dir(root);
        run_bounded_cargo_process(command, cargo, CARGO_ORACLE_STDOUT_MAX_BYTES, CARGO_ORACLE_STDERR_MAX_BYTES)
    }

    fn run_tool_version(&self, tool: &Path, args: &[&str]) -> Result<CargoOutput, RunError> {
        let output = Command::new(tool)
            .args(args)
            .output()
            .map_err(|err| RunError::Internal(format!("failed to run {}: {err}", tool.display())))?;
        Ok(CargoOutput {
            stdout: output.stdout,
            stderr: output.stderr,
            status_code: output.status.code().unwrap_or(1),
        })
    }
}

fn read_bounded_cargo_stream(reader: impl Read, limit: usize, stream: &str) -> Result<Vec<u8>, RunError> {
    let mut bytes = Vec::with_capacity(limit.min(64 * BYTES_PER_KIBIBYTE));
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| RunError::Internal(format!("reading Cargo oracle {stream}: {error}")))?;
    if bytes.len() > limit {
        return Err(RunError::Build(format!("Cargo oracle {stream} exceeds the {limit}-byte capture limit")));
    }
    Ok(bytes)
}

fn run_bounded_cargo_process(
    mut command: Command,
    cargo: &Path,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<CargoOutput, RunError> {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| RunError::Internal(format!("failed to run {}: {error}", cargo.display())))?;
    let stdout = child.stdout.take().expect("piped Cargo oracle stdout");
    let stderr = child.stderr.take().expect("piped Cargo oracle stderr");
    let (failed_tx, failed_rx) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let stdout_tx = failed_tx.clone();
        let stdout_reader = scope.spawn(move || {
            let result = read_bounded_cargo_stream(stdout, stdout_limit, "stdout");
            if result.is_err() {
                let _ = stdout_tx.send(());
            }
            result
        });
        let stderr_reader = scope.spawn(move || {
            let result = read_bounded_cargo_stream(stderr, stderr_limit, "stderr");
            if result.is_err() {
                let _ = failed_tx.send(());
            }
            result
        });
        let status = loop {
            if failed_rx.try_recv().is_ok() {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(RunError::Internal(format!("failed to run {}: {error}", cargo.display())));
                }
            }
        };
        let stdout = stdout_reader
            .join()
            .map_err(|_| RunError::Internal("Cargo oracle stdout reader panicked".to_string()))??;
        let stderr = stderr_reader
            .join()
            .map_err(|_| RunError::Internal("Cargo oracle stderr reader panicked".to_string()))??;
        let status = status
            .ok_or_else(|| RunError::Internal("Cargo oracle capture failed without a stream diagnostic".to_string()))?;
        Ok(CargoOutput {
            stdout,
            stderr,
            status_code: status.code().unwrap_or(1),
        })
    })
}

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    packages: Vec<CargoPackage>,
    workspace_root: String,
    workspace_members: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct CargoPackage {
    id: String,
    name: String,
    version: String,
    source: Option<String>,
    manifest_path: String,
    #[serde(default = "serde_default_empty_vec")]
    targets: Vec<CargoTarget>,
    #[serde(default = "serde_default_empty_btree_map")]
    features: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
struct CargoTarget {
    name: String,
    kind: Vec<String>,
    src_path: String,
}

#[derive(Debug, Clone, Default)]
struct NativeManifestInheritedString {
    value: Option<String>,
    workspace: bool,
}

impl<'de> Deserialize<'de> for NativeManifestInheritedString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        let value = toml::Value::deserialize(deserializer)?;
        if let Some(text) = value.as_str() {
            return Ok(Self {
                value: Some(text.to_string()),
                workspace: false,
            });
        }
        if let Some(table) = value.as_table() {
            let is_workspace_inherited = table.get("workspace").and_then(toml::Value::as_bool).unwrap_or(false);
            if is_workspace_inherited && table.len() == 1 {
                return Ok(Self {
                    value: None,
                    workspace: true,
                });
            }
        }
        Err(serde::de::Error::custom("expected string or { workspace = true }"))
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct NativeWorkspacePackage {
    version: Option<String>,
    edition: Option<String>,
    #[serde(default = "serde_default_none")]
    authors: Option<toml::Value>,
    #[serde(default = "serde_default_none")]
    description: Option<toml::Value>,
    #[serde(default = "serde_default_none")]
    homepage: Option<toml::Value>,
    #[serde(default = "serde_default_none")]
    license: Option<toml::Value>,
    #[serde(rename = "license-file", default = "serde_default_none")]
    license_file: Option<toml::Value>,
    #[serde(default = "serde_default_none")]
    readme: Option<toml::Value>,
    #[serde(default = "serde_default_none")]
    repository: Option<toml::Value>,
    #[serde(rename = "rust-version", default = "serde_default_none")]
    rust_version: Option<toml::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct NativeManifestPackage {
    name: String,
    version: NativeManifestInheritedString,
    #[serde(default = "serde_default_none")]
    authors: Option<toml::Value>,
    #[serde(default = "serde_default_native_manifest_inherited_string")]
    edition: NativeManifestInheritedString,
    #[serde(default = "serde_default_none")]
    build: Option<toml::Value>,
    #[serde(default = "serde_default_none")]
    description: Option<toml::Value>,
    #[serde(default = "serde_default_none")]
    homepage: Option<toml::Value>,
    #[serde(default = "serde_default_none")]
    license: Option<toml::Value>,
    #[serde(rename = "license-file", default = "serde_default_none")]
    license_file: Option<toml::Value>,
    links: Option<String>,
    #[serde(default = "serde_default_none")]
    readme: Option<toml::Value>,
    #[serde(default = "serde_default_none")]
    repository: Option<toml::Value>,
    #[serde(rename = "rust-version", default = "serde_default_none")]
    rust_version: Option<toml::Value>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct NativeManifestLib {
    name: Option<String>,
    path: Option<String>,
    #[serde(rename = "proc-macro", alias = "proc_macro", default = "serde_default_false")]
    proc_macro: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct NativeManifestBin {
    name: Option<String>,
    path: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct NativeManifestTest {
    name: Option<String>,
    path: Option<String>,
    #[serde(default = "serde_default_false")]
    harness: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct NativeManifestWorkspace {
    #[serde(default = "serde_default_empty_vec")]
    members: Vec<String>,
    #[serde(default = "serde_default_empty_btree_map")]
    dependencies: BTreeMap<String, toml::Value>,
    #[serde(default = "serde_default_native_workspace_package")]
    package: NativeWorkspacePackage,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct NativeManifestTarget {
    #[serde(default = "serde_default_empty_btree_map")]
    dependencies: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct NativeManifest {
    package: Option<NativeManifestPackage>,
    workspace: Option<NativeManifestWorkspace>,
    #[serde(default = "serde_default_none")]
    build: Option<toml::Value>,
    lib: Option<NativeManifestLib>,
    #[serde(default = "serde_default_empty_vec")]
    bin: Vec<NativeManifestBin>,
    #[serde(default = "serde_default_empty_vec")]
    test: Vec<NativeManifestTest>,
    #[serde(default = "serde_default_empty_btree_map")]
    features: BTreeMap<String, Vec<String>>,
    #[serde(default = "serde_default_empty_btree_map")]
    dependencies: BTreeMap<String, toml::Value>,
    #[serde(rename = "dev-dependencies", default = "serde_default_empty_btree_map")]
    dev_dependencies: BTreeMap<String, toml::Value>,
    #[serde(rename = "build-dependencies", default = "serde_default_empty_btree_map")]
    build_dependencies: BTreeMap<String, toml::Value>,
    #[serde(default = "serde_default_empty_btree_map")]
    patch: BTreeMap<String, BTreeMap<String, toml::Value>>,
    #[serde(default = "serde_default_empty_btree_map")]
    target: BTreeMap<String, NativeManifestTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LockPackage {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct NativeLockfileFacts {
    packages: Vec<NativeLockfilePackageFact>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct NativeLockfilePackageFact {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
    revision: Option<String>,
    dependencies: Vec<NativeLockDependencyFact>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct NativeLockDependencyFact {
    raw: String,
    name: String,
    version: Option<String>,
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CargoLockfile {
    #[serde(default = "serde_default_empty_vec")]
    package: Vec<CargoLockPackageRecord>,
}

#[derive(Debug, Deserialize)]
struct CargoLockPackageRecord {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
    #[serde(default = "serde_default_empty_vec")]
    dependencies: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeFeatureResolutionRequest {
    feature_defs: BTreeMap<String, Vec<String>>,
    optional_dependencies: BTreeSet<String>,
    explicit_features: Vec<String>,
    all_features: bool,
    no_default_features: bool,
}
/// Source-derived unit topology, not a protected-execution action closure.
/// Build scripts may spawn additional tools; those require their own concrete
/// recipes and observed producer bindings before a promoted proof can launch.
pub(crate) struct CargoFreeUnitTopology {
    pub(crate) native_registry_sources: NativeRegistrySourcePlanningSummary,
    pub(crate) native_host_graph: NativeHostUnitGraphPlanningSummary,
    pub(crate) graph: UnitDerivationGraphSummary,
    pub(crate) effects: Vec<mantle_rust_plan_core::ExistingUnitEffect>,
}

/// Plans the exact units selected by `execute_rust_unit_topology` using source
/// and policy only. Neither Cargo nor rustc is executed or required to exist.
/// In particular, compiler-version claims are absent from this result.
pub(crate) fn plan_cargo_free_unit_topology(
    options: &RustPlanOptions,
    vendor_roots: &[PathBuf],
) -> Result<CargoFreeUnitTopology, RunError> {
    validate_options(options)?;
    if !options.no_cargo_oracle {
        return Err(RunError::Internal("source-only topology requires no_cargo_oracle".to_string()));
    }
    let inputs = plan_cargo_free_source_inputs(options, Some(vendor_roots))?;
    if !inputs.source_closure.ready || !inputs.cargo_mode.blockers.is_empty() {
        return Err(RunError::Internal(format!(
            "Cargo-free source topology is blocked: {:?}{}",
            inputs.cargo_mode.blockers,
            cargo_free_blocker_detail(&inputs)
        )));
    }
    let graph = inputs.native_layers.derivations;
    let reject = |blocker: RustUnitExecutionBlocker| {
        RunError::Internal(format!("Cargo-free topology {}: {}", blocker.class, blocker.message))
    };
    if !graph.ready {
        return Err(RunError::Internal(format!("Cargo-free unit derivation graph is blocked: {:?}", graph.blockers)));
    }
    if let Some(blocker) = validate_native_registry_topology_inputs(&inputs.registry_sources, &graph) {
        return Err(reject(blocker));
    }
    if let Some(blocker) =
        validate_native_host_artifact_topology_inputs(&inputs.native_layers.host_units, &graph, "topology")
    {
        return Err(reject(blocker));
    }
    if let Some(blocker) = validate_role_sensitive_artifact_graph(&graph, &options.host_triple) {
        return Err(reject(blocker));
    }
    let topology = combined_unit_topology(&graph).map_err(reject)?;
    if topology.ordered_indices.is_empty() {
        return Err(RunError::Internal("Cargo-free source topology has no executable units".to_string()));
    }
    let facts = existing_topology_unit_facts(&graph, &topology).map_err(reject)?;
    let effects = mantle_rust_plan_app::plan_existing_unit_effects(facts)
        .map_err(|blockers| RunError::Internal(format!("Cargo-free unit effects are blocked: {blockers:?}")))?;
    Ok(CargoFreeUnitTopology {
        native_registry_sources: inputs.registry_sources,
        native_host_graph: inputs.native_layers.host_units,
        graph,
        effects,
    })
}

pub(crate) fn capture_rust_plan(options: &RustPlanOptions) -> Result<RustPlanReceipt, RunError> {
    capture_rust_plan_from_source(options, CaptureProcessSource::Process(std::marker::PhantomData))
}

#[cfg(test)]
fn capture_rust_plan_from_fixed(options: &RustPlanOptions, oracle: &FixedOracle) -> Result<RustPlanReceipt, RunError> {
    capture_rust_plan_from_source(options, CaptureProcessSource::Fixed(oracle))
}

fn capture_rust_plan_from_source(
    options: &RustPlanOptions,
    source: CaptureProcessSource<'_>,
) -> Result<RustPlanReceipt, RunError> {
    validate_options(options)?;
    let mut adapter = RustPlanCaptureAdapter {
        options,
        source,
        original_error: None,
        metadata: None,
        unit_graph: None,
        receipt: None,
    };
    let request = mantle_rust_plan_app::WorkspaceFactsRequest {
        roots: options.workspace_members.iter().cloned().collect(),
        profile: options.profile.clone(),
    };
    mantle_rust_plan_app::capture_existing_plan(&mut adapter, &request, !options.no_cargo_oracle).map_err(|error| {
        adapter.original_error.take().unwrap_or_else(|| {
            RunError::Internal(format!("Rust plan capture adapter {}: {}", error.code, error.detail))
        })
    })?;
    adapter
        .receipt
        .ok_or_else(|| RunError::Internal("Rust plan capture adapter did not produce a receipt".to_string()))
}

struct RustPlanCaptureAdapter<'a> {
    options: &'a RustPlanOptions,
    source: CaptureProcessSource<'a>,
    original_error: Option<RunError>,
    metadata: Option<CargoMetadata>,
    unit_graph: Option<Value>,
    receipt: Option<RustPlanReceipt>,
}

impl RustPlanCaptureAdapter<'_> {
    fn capture<T>(&mut self, outcome: Result<T, RunError>) -> Result<T, mantle_rust_plan_app::AdapterError> {
        outcome.map_err(|error| {
            self.original_error = Some(error);
            mantle_rust_plan_app::AdapterError::new("rust-plan-capture-failed", "Rust plan capture capability failed")
        })
    }
}

impl mantle_rust_plan_app::CargoOracleCapture for RustPlanCaptureAdapter<'_> {
    fn inspect_cargo_version(&mut self) -> Result<String, mantle_rust_plan_app::AdapterError> {
        let output = self.source.run_tool_version(&self.options.cargo, &["--version"]);
        self.capture(run_checked_text(output, "cargo --version"))
    }

    fn capture_metadata_and_graph(
        &mut self,
        _request: &mantle_rust_plan_app::OracleCaptureRequest<'_>,
    ) -> Result<(), mantle_rust_plan_app::AdapterError> {
        let output = self.source.run_cargo(&self.options.root, &self.options.cargo, &metadata_args());
        let metadata_bytes = self.capture(run_checked_bytes(output, "cargo metadata"))?;
        let metadata: CargoMetadata = self.capture(
            serde_json::from_slice(&metadata_bytes)
                .map_err(|error| RunError::Internal(format!("cargo metadata did not emit valid JSON: {error}"))),
        )?;
        let output = self.source.run_cargo(&self.options.root, &self.options.cargo, &unit_graph_args(self.options));
        let unit_graph_bytes = self.capture(run_checked_bytes(output, "cargo build --unit-graph"))?;
        let unit_graph: Value = self.capture(serde_json::from_slice(&unit_graph_bytes).map_err(|error| {
            RunError::Internal(format!("cargo build --unit-graph did not emit valid JSON: {error}"))
        }))?;
        self.metadata = Some(metadata);
        self.unit_graph = Some(unit_graph);
        Ok(())
    }
}

impl mantle_rust_plan_app::CompilerInspection for RustPlanCaptureAdapter<'_> {
    fn inspect_compiler(
        &mut self,
        _request: &mantle_rust_plan_app::CompilerInspectionRequest<'_>,
    ) -> Result<mantle_rust_plan_app::CompilerFacts, mantle_rust_plan_app::AdapterError> {
        let output = self.source.run_tool_version(&self.options.rustc, &["-vV"]);
        let version = self.capture(run_checked_text(output, "rustc -vV"))?;
        Ok(mantle_rust_plan_app::CompilerFacts {
            rustc_version_verbose: version,
        })
    }
}

impl mantle_rust_plan_app::WorkspaceFactsSource for RustPlanCaptureAdapter<'_> {
    fn load_workspace_facts(
        &mut self,
        _request: &mantle_rust_plan_app::WorkspaceFactsRequest,
        cargo_version: Option<&str>,
        compiler: &mantle_rust_plan_app::CompilerFacts,
    ) -> Result<(), mantle_rust_plan_app::AdapterError> {
        let outcome = if self.options.no_cargo_oracle {
            build_captured_rust_plan_without_cargo(self.options, &compiler.rustc_version_verbose)
        } else {
            let cargo_version = self.capture(cargo_version.ok_or_else(|| {
                RunError::Internal("Rust plan capture adapter is missing the Cargo version".to_string())
            }))?;
            let metadata = self
                .metadata
                .take()
                .ok_or_else(|| RunError::Internal("Rust plan capture adapter is missing Cargo metadata".to_string()));
            let metadata = self.capture(metadata)?;
            let graph = self.unit_graph.take().ok_or_else(|| {
                RunError::Internal("Rust plan capture adapter is missing the Cargo unit graph".to_string())
            });
            let graph = self.capture(graph)?;
            build_captured_rust_plan_with_oracle(
                self.options,
                cargo_version,
                &compiler.rustc_version_verbose,
                metadata,
                graph,
            )
        };
        self.receipt = Some(self.capture(outcome)?);
        Ok(())
    }
}

fn rust_plan_cargo_mode(no_cargo_oracle: bool, blockers: Vec<String>) -> RustPlanCargoModeSummary {
    let decision = mantle_rust_plan_app::classify_rust_plan_compatibility(no_cargo_oracle, &blockers);
    let compatibility_surface_matrix = RustPlanCompatibilitySurfaceMatrixSummary {
        matrix_id: RUST_COMPATIBILITY_MATRIX_ID.to_string(),
        matrix_path: RUST_COMPATIBILITY_MATRIX_PATH.to_string(),
        evidence_class: decision.compatibility_class.clone(),
        status: decision.status,
        surface_ids: decision.surface_ids,
        blocker_classes: decision.blocker_classes,
        non_claims: decision.non_claims.clone(),
    };
    RustPlanCargoModeSummary {
        no_cargo_oracle,
        compatibility_class: decision.compatibility_class,
        project_build_status: RUST_PLAN_STATUS_NOT_DEFAULT_PROJECT_BUILD.to_string(),
        compatibility_surface_matrix,
        blockers,
        non_claims: decision.non_claims,
    }
}

struct NativePlanningLayers {
    package_targets: NativePackageTargetPlanningSummary,
    units: NativeUnitGraphPlanningSummary,
    host_units: NativeHostUnitGraphPlanningSummary,
    derivations: UnitDerivationGraphSummary,
}

struct NativePlanningInputs<'a> {
    options: &'a RustPlanOptions,
    unit_graph: &'a Value,
    packages: &'a [CargoPackage],
    workspace_members: &'a [String],
    source_closure: &'a SourceClosureSummary,
    registry_sources: &'a NativeRegistrySourcePlanningSummary,
    git_sources: &'a NativeGitSourcePlanningSummary,
}

fn summarize_native_planning_layers(inputs: NativePlanningInputs<'_>) -> Result<NativePlanningLayers, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.options.profile.is_empty());
    let package_targets = summarize_native_package_target_planning_from_inputs(NativePackagePlanningInputs {
        root: &inputs.options.root,
        options: inputs.options,
        unit_graph: inputs.unit_graph,
        cargo_packages: inputs.packages,
        workspace_members: inputs.workspace_members,
        source_closure: inputs.source_closure,
        registry_sources: inputs.registry_sources,
        git_sources: inputs.git_sources,
    })?;
    let units = summarize_native_unit_graph_planning(
        inputs.unit_graph,
        inputs.source_closure,
        &package_targets,
        inputs.options,
    )?;
    let (host_units, _) = summarize_native_host_unit_graph_planning_from_inputs(NativeHostPlanningInputs {
        unit_graph: inputs.unit_graph,
        source_closure: inputs.source_closure,
        registry_sources: inputs.registry_sources,
        package_planning: &package_targets,
        unit_planning: &units,
        options: inputs.options,
    })?;
    let derivations = summarize_unit_derivation_graph_with_native(
        inputs.unit_graph,
        inputs.source_closure,
        inputs.options,
        Some(&units),
        Some(&host_units),
    )?;
    Ok(NativePlanningLayers {
        package_targets,
        units,
        host_units,
        derivations,
    })
}

fn rust_plan_invocation(options: &RustPlanOptions) -> RustPlanInvocation {
    RustPlanInvocation {
        profile: options.profile.clone(),
        targets: sorted_strings(options.targets.clone()),
        features: sorted_strings(options.features.clone()),
        all_features: options.all_features,
        no_default_features: options.no_default_features,
        deterministic_release_paths: options.deterministic_release_paths,
        path_remaps: options.path_remaps.clone(),
    }
}

struct RustPlanReceiptInputs {
    cargo_mode: RustPlanCargoModeSummary,
    workspace_root: String,
    cargo_version: String,
    rustc_version_verbose: String,
    lockfile: LockfileIdentity,
    cargo_packages: Vec<CargoPackage>,
    workspace_members: Vec<String>,
    source_closure: SourceClosureSummary,
    registry_sources: NativeRegistrySourcePlanningSummary,
    git_sources: NativeGitSourcePlanningSummary,
    native_layers: NativePlanningLayers,
    unit_graph: Value,
}

fn build_rust_plan_receipt(
    options: &RustPlanOptions,
    inputs: RustPlanReceiptInputs,
) -> Result<RustPlanReceipt, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.workspace_root.is_empty());
    let package_count = inputs.cargo_packages.len();
    let packages = summarize_packages(inputs.cargo_packages, &inputs.workspace_members);
    let mut receipt = RustPlanReceipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        cargo_mode: inputs.cargo_mode,
        workspace_root: inputs.workspace_root,
        cargo_version: inputs.cargo_version,
        rustc_version_verbose: inputs.rustc_version_verbose,
        lockfile: inputs.lockfile,
        invocation: rust_plan_invocation(options),
        package_count,
        packages,
        source_closure: inputs.source_closure,
        native_registry_source_planning: inputs.registry_sources,
        native_git_source_planning: inputs.git_sources,
        native_package_target_planning: inputs.native_layers.package_targets,
        native_unit_graph_planning: inputs.native_layers.units,
        native_host_unit_graph_planning: inputs.native_layers.host_units,
        unit_graph: summarize_unit_graph(inputs.unit_graph)?,
        unit_derivation_graph: inputs.native_layers.derivations,
        receipt_hash: String::new(),
    };
    receipt.receipt_hash = receipt_hash(&receipt)?;
    Ok(receipt)
}

fn build_captured_rust_plan_with_oracle(
    options: &RustPlanOptions,
    cargo_version: &str,
    rustc_version_verbose: &str,
    metadata: CargoMetadata,
    unit_graph_value: Value,
) -> Result<RustPlanReceipt, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };

    let lock_packages = parse_lockfile_packages(&options.root)?;
    let source_closure_packages = cargo_packages_with_declared_git_manifests(&options.root, &metadata.packages);
    let source_closure = summarize_source_closure(&source_closure_packages, &lock_packages)?;
    let lockfile = lockfile_identity(&options.root)?;
    let native_registry_source_planning =
        summarize_native_registry_source_planning(&options.root, &metadata.packages, &lock_packages, &lockfile)?;
    let native_git_source_planning =
        summarize_native_git_source_planning(&metadata.packages, &lock_packages, &lockfile, &source_closure)?;
    let mut planning_options = options.clone();
    planning_options.workspace_members = metadata.workspace_members.iter().cloned().collect();
    let native_layers = summarize_native_planning_layers(NativePlanningInputs {
        options: &planning_options,
        unit_graph: &unit_graph_value,
        packages: &metadata.packages,
        workspace_members: &metadata.workspace_members,
        source_closure: &source_closure,
        registry_sources: &native_registry_source_planning,
        git_sources: &native_git_source_planning,
    })?;
    build_rust_plan_receipt(options, RustPlanReceiptInputs {
        cargo_mode: rust_plan_cargo_mode(false, Vec::new()),
        workspace_root: normalize_path_string(Path::new(&metadata.workspace_root)),
        cargo_version: cargo_version.trim().to_string(),
        rustc_version_verbose: rustc_version_verbose.trim().to_string(),
        lockfile,
        cargo_packages: metadata.packages,
        workspace_members: metadata.workspace_members,
        source_closure,
        registry_sources: native_registry_source_planning,
        git_sources: native_git_source_planning,
        native_layers,
        unit_graph: unit_graph_value,
    })
}

fn cargo_free_planning_blockers(layers: &NativePlanningLayers) -> Vec<String> {
    mantle_rust_plan_core::classify_cargo_free_planning_blockers([
        layers.package_targets.ready,
        layers.units.ready,
        layers.host_units.ready,
        layers.derivations.ready,
    ])
}

fn build_captured_rust_plan_without_cargo(
    options: &RustPlanOptions,
    rustc_version_verbose: &str,
) -> Result<RustPlanReceipt, RunError> {
    let mut inputs = plan_cargo_free_source_inputs(options, None)?;
    inputs.rustc_version_verbose = rustc_version_verbose.trim().to_string();
    build_rust_plan_receipt(options, inputs)
}

/// Readiness class names alone cannot identify a blocked unit. Project the
/// first concrete blockers from every planned layer, bounded so a large broken
/// graph cannot flood diagnostics.
fn cargo_free_blocker_detail(inputs: &RustPlanReceiptInputs) -> String {
    const BLOCKERS_MAX: usize = 8;
    const DETAIL_BYTES_MAX: usize = 4096;
    let mut detail = String::new();
    let mut push = |label: &str, entries: Vec<String>| {
        for entry in entries.into_iter().take(BLOCKERS_MAX) {
            if detail.len() >= DETAIL_BYTES_MAX {
                detail.push_str(" | detailed blockers truncated");
                return;
            }
            detail.push_str(&format!(" | {label}: {entry}"));
        }
    };
    push(
        "source-closure",
        inputs
            .source_closure
            .blockers
            .iter()
            .map(|blocker| format!("{}: {}", blocker.class, blocker.message))
            .collect(),
    );
    push(
        "package-targets",
        inputs
            .native_layers
            .package_targets
            .blockers
            .iter()
            .map(|blocker| format!("{}: {}", blocker.class, blocker.message))
            .collect(),
    );
    push(
        "units",
        inputs
            .native_layers
            .units
            .blockers
            .iter()
            .map(|blocker| format!("{}: {}", blocker.class, blocker.message))
            .collect(),
    );
    push(
        "host-units",
        inputs
            .native_layers
            .host_units
            .blockers
            .iter()
            .map(|blocker| format!("{}: {}", blocker.class, blocker.message))
            .collect(),
    );
    push(
        "derivations",
        inputs
            .native_layers
            .derivations
            .blockers
            .iter()
            .map(|blocker| format!("{}: {}", blocker.class, blocker.message))
            .collect(),
    );
    if detail.len() > DETAIL_BYTES_MAX {
        detail.truncate(DETAIL_BYTES_MAX);
    }
    detail
}

// Source topology does not depend on an executable compiler. Keeping this
// boundary below compiler capture lets a proof enumerate both future stages
// before either their compiler or stage1 Mantle has been produced.
fn plan_cargo_free_source_inputs(
    options: &RustPlanOptions,
    explicit_vendor_roots: Option<&[PathBuf]>,
) -> Result<RustPlanReceiptInputs, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let lockfile_facts = parse_lockfile_facts(&options.root)?;
    let lock_packages = lock_packages_from_facts(&lockfile_facts);
    let mut vendor_blockers = Vec::new();
    let discovered_vendor_roots;
    let vendor_roots = if let Some(roots) = explicit_vendor_roots {
        roots
    } else {
        discovered_vendor_roots = declared_vendor_roots(&options.root, &mut vendor_blockers);
        &discovered_vendor_roots
    };
    let native_path_packages = native_path_cargo_packages(&options.root, options)?;
    let workspace_manifest_paths = native_workspace_manifest_paths(&options.root, &mut Vec::new())
        .into_iter()
        .map(|path| normalize_path_string(&path))
        .collect::<BTreeSet<_>>();
    let workspace_members = native_path_packages
        .iter()
        .filter(|package| workspace_manifest_paths.contains(&package.manifest_path))
        .map(|package| package.id.clone())
        .collect::<Vec<_>>();
    let lock_source_packages = native_reachable_lock_source_cargo_packages(
        vendor_roots,
        &lockfile_facts,
        &lock_packages,
        &native_path_packages,
    );
    let mut registry_input_packages = native_path_packages.clone();
    registry_input_packages.extend(lock_source_packages.clone());
    registry_input_packages.sort_by(|left, right| left.id.cmp(&right.id));
    registry_input_packages.dedup_by(|left, right| left.id == right.id);
    let lockfile = lockfile_identity(&options.root)?;
    let native_registry_source_planning = summarize_native_registry_source_planning_with_roots(
        &options.root,
        &registry_input_packages,
        &lock_packages,
        &lockfile,
        vendor_roots,
        vendor_blockers,
    )?;
    let mut native_cargo_packages = native_path_packages;
    native_cargo_packages.extend(native_registry_cargo_packages_from_sources(&native_registry_source_planning.sources));
    native_cargo_packages.extend(native_git_cargo_packages_from_lock(&lock_source_packages));
    native_cargo_packages.sort_by(|left, right| left.id.cmp(&right.id));
    native_cargo_packages.dedup_by(|left, right| left.id == right.id);
    let source_closure = summarize_source_closure(&native_cargo_packages, &lock_packages)?;
    let native_git_source_planning =
        summarize_native_git_source_planning(&native_cargo_packages, &lock_packages, &lockfile, &source_closure)?;
    let unit_graph_value = empty_native_unit_graph_value();
    let mut planning_options = options.clone();
    planning_options.workspace_members = workspace_members.iter().cloned().collect();
    let native_layers = summarize_native_planning_layers(NativePlanningInputs {
        options: &planning_options,
        unit_graph: &unit_graph_value,
        packages: &native_cargo_packages,
        workspace_members: &workspace_members,
        source_closure: &source_closure,
        registry_sources: &native_registry_source_planning,
        git_sources: &native_git_source_planning,
    })?;
    let blockers = cargo_free_planning_blockers(&native_layers);
    Ok(RustPlanReceiptInputs {
        cargo_mode: rust_plan_cargo_mode(true, blockers),
        workspace_root: normalize_path_string(&options.root),
        cargo_version: "cargo-free:no-cargo-oracle".to_string(),
        rustc_version_verbose: String::new(),
        lockfile,
        cargo_packages: native_cargo_packages,
        workspace_members,
        source_closure,
        registry_sources: native_registry_source_planning,
        git_sources: native_git_source_planning,
        native_layers,
        unit_graph: unit_graph_value,
    })
}

pub(crate) fn default_profile() -> String {
    select_command_profile("build", false, None).expect("built-in build command profile resolves")
}

pub(crate) fn load_root_profile_table(root: &Path) -> Result<CargoProfileTable, RunError> {
    let manifest_path = root.join("Cargo.toml");
    let manifest = match fs::read_to_string(&manifest_path) {
        Ok(manifest) => manifest,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(CargoProfileTable::default()),
        Err(error) => return Err(RunError::Internal(format!("reading {}: {error}", manifest_path.display()))),
    };
    parse_profile_table(&manifest).map_err(|error| RunError::Internal(error.to_string()))
}

fn selected_root_profile(options: &RustPlanOptions) -> Result<CargoProfileSettings, RunError> {
    resolve_profile(&options.profile_table, &options.profile).map_err(|error| RunError::Internal(error.to_string()))
}

fn resolved_profile_policy(profile: &str) -> CargoProfilePolicy {
    debug_assert!(!profile.is_empty());
    let policy = resolve_profile_policy(profile).expect("validated Cargo profile must resolve");
    debug_assert_eq!(policy.selected_profile, profile);
    policy
}

fn append_profile_codegen_args(args: &mut Vec<String>, profile: &str, use_build_override: bool, dual_use: bool) {
    debug_assert!(!args.is_empty());
    debug_assert!(!profile.is_empty());
    let policy = resolve_unit_profile_policy(profile, use_build_override, dual_use)
        .expect("validated Cargo profile must resolve");
    let settings = policy.build_override.as_ref().map_or(&policy.settings, |build_override| &build_override.settings);
    args.extend(profile_codegen_args(settings));
}

fn resolved_unit_manifest_profile(
    options: &RustPlanOptions,
    source_closure: &SourceClosureSummary,
    package_id: &str,
    package_name: Option<&str>,
    package_root: Option<&str>,
    execution_kind: &str,
    dual_use: bool,
) -> CargoProfilePolicy {
    let table = &options.profile_table;
    let source = source_closure.sources.iter().find(|source| source.package_id == package_id);
    let package_name = package_name.or_else(|| source.map(|source| source.name.as_str())).unwrap_or(package_id);
    let package_root = package_root
        .map(Path::new)
        .or_else(|| source.and_then(|source| Path::new(&source.manifest_path).parent()));
    let is_workspace_path = source.is_none_or(|source| source.kind == SourceKind::Path);
    let fallback_member = is_workspace_path && package_root.is_some_and(|root| root.starts_with(&options.root));
    let is_workspace_member = if options.workspace_members.is_empty() {
        fallback_member
    } else {
        options.workspace_members.contains(package_id)
    };
    let use_build_override = unit_uses_profile_build_override(execution_kind);
    let role = if use_build_override {
        CargoProfileUnitRole::Host { dual_use }
    } else {
        CargoProfileUnitRole::Target
    };
    let selected = select_unit_profile(table, &options.profile, role, package_name, is_workspace_member)
        .expect("validated root Cargo profile must select each unit");
    let base = resolve_profile(table, &options.profile).expect("validated root Cargo profile must resolve");
    let build_override = use_build_override.then(|| CargoBuildOverridePolicy {
        dual_use,
        environment: build_override_environment_from_settings(&selected),
        settings: selected.clone(),
    });
    CargoProfilePolicy {
        selected_profile: options.profile.clone(),
        settings: if use_build_override { base } else { selected },
        incremental: false,
        build_override,
    }
}

fn append_resolved_profile_codegen_args(args: &mut Vec<String>, settings: &CargoProfileSettings) {
    debug_assert!(!args.is_empty());
    debug_assert!(!settings.opt_level.is_empty());
    args.extend(profile_codegen_args(settings));
}

struct RecordedProfilePolicyInputs<'a> {
    package_id: &'a str,
    package_name: Option<&'a str>,
    package_root: Option<&'a str>,
    execution_kind: &'a str,
}

fn append_recorded_profile_policies(
    env: &mut BTreeMap<String, String>,
    inputs: RecordedProfilePolicyInputs<'_>,
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) {
    let current = resolved_unit_manifest_profile(
        options,
        source_closure,
        inputs.package_id,
        inputs.package_name,
        inputs.package_root,
        inputs.execution_kind,
        false,
    );
    let host = resolved_unit_manifest_profile(
        options,
        source_closure,
        inputs.package_id,
        inputs.package_name,
        inputs.package_root,
        HOST_DEPENDENCY_EXECUTION_KIND,
        false,
    );
    let dual_host = resolved_unit_manifest_profile(
        options,
        source_closure,
        inputs.package_id,
        inputs.package_name,
        inputs.package_root,
        HOST_DEPENDENCY_EXECUTION_KIND,
        true,
    );
    for (key, policy) in [
        (PROFILE_POLICY_ENV, current),
        (PROFILE_HOST_POLICY_ENV, host),
        (PROFILE_DUAL_HOST_POLICY_ENV, dual_host),
    ] {
        env.insert(key.to_string(), serde_json::to_string(&policy).expect("Cargo profile policy serializes"));
    }
}

fn unit_uses_profile_build_override(execution_kind: &str) -> bool {
    execution_kind == HOST_EXECUTION_KIND || execution_kind == HOST_DEPENDENCY_EXECUTION_KIND
}

fn profile_build_override_dual_use(unit: &RustUnitDerivationSummary) -> Result<bool, RunError> {
    debug_assert!(!unit.unit_id.is_empty());
    debug_assert!(!unit.execution_kind.is_empty());
    if !unit_uses_profile_build_override(&unit.execution_kind) {
        return Ok(false);
    }
    if unit.derivation.env.get(PROFILE_BUILD_OVERRIDE_ENV).map(String::as_str) != Some(CARGO_DEBUG_TRUE) {
        return Err(RunError::Internal(format!(
            "profile-build-override-parity: unit {} is missing its build-override record",
            unit.unit_id
        )));
    }
    let Some(value) = unit.derivation.env.get(PROFILE_BUILD_OVERRIDE_DUAL_USE_ENV) else {
        return Err(RunError::Internal(format!(
            "profile-build-override-parity: unit {} is missing its dual-use decision",
            unit.unit_id
        )));
    };
    value.parse::<bool>().map_err(|_| {
        RunError::Internal(format!(
            "profile-build-override-parity: unit {} has invalid dual-use decision `{value}`",
            unit.unit_id
        ))
    })
}

fn profile_policy_for_receipt(unit: &RustUnitDerivationSummary) -> Result<Option<CargoProfilePolicy>, RunError> {
    if unit.profile.is_empty() {
        return Ok(None);
    }
    let use_build_override = unit_uses_profile_build_override(&unit.execution_kind);
    let dual_use = profile_build_override_dual_use(unit)?;
    if let Some(serialized) = unit.derivation.env.get(PROFILE_POLICY_ENV) {
        let mut policy = serde_json::from_str::<CargoProfilePolicy>(serialized).map_err(|error| {
            RunError::Internal(format!("invalid recorded Cargo profile policy for unit {}: {error}", unit.unit_id))
        })?;
        if let Some(build_override) = policy.build_override.as_mut() {
            build_override.dual_use = dual_use;
        }
        return Ok(Some(policy));
    }
    let policy = resolve_unit_profile_policy(&unit.profile, use_build_override, dual_use)
        .map_err(|error| RunError::Internal(error.to_string()))?;
    Ok(Some(policy))
}

fn empty_native_unit_graph_value() -> Value {
    serde_json::json!({"units": []})
}

fn validate_options(options: &RustPlanOptions) -> Result<(), RunError> {
    if !options.root.is_dir() {
        return Err(RunError::Internal(format!("Rust plan root is not a directory: {}", options.root.display())));
    }
    if options.host_triple.is_empty() {
        return Err(RunError::Internal("Rust plan requires an explicit compiler host triple".to_string()));
    }
    selected_root_profile(options)?;
    if options.all_features && !options.features.is_empty() {
        return Err(RunError::Internal("--all-features cannot be combined with --features".to_string()));
    }
    Ok(())
}

fn run_checked_text(result: Result<CargoOutput, RunError>, label: &str) -> Result<String, RunError> {
    let bytes = run_checked_bytes(result, label)?;
    String::from_utf8(bytes).map_err(|err| RunError::Internal(format!("{label} emitted non-UTF-8 output: {err}")))
}

fn run_checked_bytes(result: Result<CargoOutput, RunError>, label: &str) -> Result<Vec<u8>, RunError> {
    let output = result?;
    if output.stdout.len() > CARGO_ORACLE_STDOUT_MAX_BYTES {
        return Err(RunError::Build(format!(
            "Cargo oracle stdout exceeds the {CARGO_ORACLE_STDOUT_MAX_BYTES}-byte capture limit"
        )));
    }
    if output.stderr.len() > CARGO_ORACLE_STDERR_MAX_BYTES {
        return Err(RunError::Build(format!(
            "Cargo oracle stderr exceeds the {CARGO_ORACLE_STDERR_MAX_BYTES}-byte capture limit"
        )));
    }
    if output.status_code != 0 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(RunError::Build(format!(
            "Rust package planning failed at {label} with exit code {}: {}",
            output.status_code,
            stderr.trim()
        )));
    }
    Ok(output.stdout)
}

fn metadata_args() -> Vec<String> {
    vec![
        "metadata".to_string(),
        "--locked".to_string(),
        "--format-version".to_string(),
        "1".to_string(),
    ]
}

fn unit_graph_args(options: &RustPlanOptions) -> Vec<String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut args = vec![
        "build".to_string(),
        "-Z".to_string(),
        "unstable-options".to_string(),
        "--unit-graph".to_string(),
        "--locked".to_string(),
        "--profile".to_string(),
        options.profile.clone(),
    ];
    for target in sorted_strings(options.targets.clone()) {
        args.push("--target".to_string());
        args.push(target);
    }
    if options.no_default_features {
        args.push("--no-default-features".to_string());
    }
    if options.all_features {
        args.push("--all-features".to_string());
    }
    if !options.features.is_empty() {
        args.push("--features".to_string());
        args.push(sorted_strings(options.features.clone()).join(","));
    }
    args
}

struct SingleUnitDelegate<'a> {
    unit: &'a RustUnitDerivationSummary,
    executions: Vec<RustUnitExecutionReceipt>,
}

impl SelectedUnitExecutionDelegate for SingleUnitDelegate<'_> {
    fn expected_unit(&self, index: usize) -> Option<&RustUnitDerivationSummary> {
        (index == 0).then_some(self.unit)
    }

    fn is_unit_supported(&self, unit: &RustUnitDerivationSummary, _index: usize) -> bool {
        is_supported_target_unit(unit)
    }

    fn bind_unit(
        &mut self,
        _index: usize,
        selected: &RustUnitDerivationSummary,
    ) -> Result<Result<RustUnitDerivationSummary, RustUnitExecutionBlocker>, RunError> {
        Ok(Ok(selected.clone()))
    }

    fn failure_blocker(
        &self,
        _index: usize,
        selected: &RustUnitDerivationSummary,
        receipt: &RustUnitExecutionReceipt,
    ) -> Option<RustUnitExecutionBlocker> {
        topology_unit_failed_blocker(
            receipt,
            "unit-execution-failed",
            format!("unit {} did not execute successfully", selected.unit_id),
        )
    }

    fn record_success_outputs(
        &mut self,
        _ctx: SelectedUnitSuccessContext<'_>,
    ) -> Result<Option<RustUnitExecutionBlocker>, RunError> {
        Ok(None)
    }

    fn executions(&self) -> &[RustUnitExecutionReceipt] {
        &self.executions
    }

    fn push_execution(&mut self, receipt: RustUnitExecutionReceipt) {
        self.executions.push(receipt);
    }

    fn metadata_runs(&self) -> &[BuildScriptMetadataRunReceipt] {
        &[]
    }

    fn last_metadata_run(&self) -> Option<&BuildScriptMetadataRunReceipt> {
        None
    }
}

pub(crate) fn execute_first_supported_rust_unit(
    graph: &UnitDerivationGraphSummary,
    options: &RustUnitExecutionOptions,
) -> Result<RustUnitExecutionReceipt, RunError> {
    debug_assert!(!options.rustc.as_os_str().is_empty());
    debug_assert!(!options.output_root.as_os_str().is_empty());
    let Some(unit) = graph.derivations.iter().find(|unit| is_supported_target_unit(unit)) else {
        return blocked_execution_receipt(BlockedExecutionReceiptInputs {
            unit: None,
            class: "missing-supported-unit",
            message: "unit_derivation_graph does not contain a supported target lib/bin unit",
        });
    };
    if !graph.ready {
        return blocked_execution_receipt(BlockedExecutionReceiptInputs {
            unit: Some(unit),
            class: "unit-derivation-graph-blocked",
            message: "unit_derivation_graph is not ready; resolve planning blockers before execution",
        });
    }
    let has_selected_producer = unit
        .dependency_artifacts
        .iter()
        .map(|artifact| (&artifact.package_id, artifact.producer_unit_id.as_deref()))
        .chain(
            unit.consumed_host_artifacts
                .iter()
                .map(|artifact| (&artifact.package_id, artifact.producer_unit_id.as_deref())),
        )
        .chain(
            unit.metadata_dependencies
                .iter()
                .map(|dependency| (&dependency.package_id, dependency.producer_unit_id.as_deref())),
        )
        .any(|(package_id, producer_id)| {
            graph.derivations.iter().any(|candidate| {
                candidate.unit_id != unit.unit_id
                    && (producer_id == Some(candidate.unit_id.as_str())
                        || producer_id.is_none() && candidate.package_id == *package_id)
            })
        });
    if has_selected_producer {
        return blocked_execution_receipt(BlockedExecutionReceiptInputs {
            unit: Some(unit),
            class: "isolated-unit-has-selected-producer",
            message: "the first-unit execution surface cannot isolate a unit with a selected producer",
        });
    }
    let effects = match plan_selected_rust_unit_effects(&[unit]) {
        Ok(effects) => effects,
        Err(blocker) => {
            return blocked_execution_receipt(BlockedExecutionReceiptInputs {
                unit: Some(unit),
                class: &blocker.class,
                message: &blocker.message,
            });
        }
    };
    let mut delegate = SingleUnitDelegate {
        unit,
        executions: Vec::with_capacity(1),
    };
    let outcome = execute_selected_units_via_app(&effects, options, &mut delegate)?;
    if let Some(receipt) = delegate.executions.pop() {
        return Ok(receipt);
    }
    let blocker = outcome.blocker.ok_or_else(|| {
        RunError::Internal("Rust plan adapter finished first supported unit without a receipt".to_string())
    })?;
    blocked_execution_receipt(BlockedExecutionReceiptInputs {
        unit: Some(unit),
        class: &blocker.class,
        message: &blocker.message,
    })
}

struct RustUnitDependencyChain<'a> {
    consumer: &'a RustUnitDerivationSummary,
    dependency: &'a RustDependencyArtifact,
    producer: &'a RustUnitDerivationSummary,
}

fn first_supported_rust_unit_dependency_chain(
    graph: &UnitDerivationGraphSummary,
) -> Result<RustUnitDependencyChain<'_>, RustUnitExecutionBlocker> {
    debug_assert!(graph.ready);
    let consumer = graph
        .derivations
        .iter()
        .find(|unit| is_supported_target_unit(unit) && !unit.dependency_artifacts.is_empty())
        .ok_or_else(|| RustUnitExecutionBlocker {
            class: "missing-dependency-chain".to_string(),
            message: "unit_derivation_graph does not contain a supported target unit with dependency artifacts"
                .to_string(),
        })?;
    if !consumer.consumed_host_artifacts.is_empty() {
        return Err(RustUnitExecutionBlocker {
            class: "unsupported-chain-shape".to_string(),
            message: "bounded dependency-chain execution does not yet support host/proc-macro/build-script artifacts"
                .to_string(),
        });
    }
    if consumer.dependency_artifacts.len() != UNIQUE_CANDIDATE_COUNT {
        return Err(RustUnitExecutionBlocker {
            class: "unsupported-chain-shape".to_string(),
            message: "bounded dependency-chain execution currently supports exactly one producer dependency artifact"
                .to_string(),
        });
    }
    let dependency = &consumer.dependency_artifacts[0];
    let producer = graph
        .derivations
        .iter()
        .find(|unit| {
            is_supported_target_unit(unit)
                && unit.package_id == dependency.package_id
                && unit.target_kind == "lib"
                && unit.dependency_artifacts.is_empty()
                && unit.consumed_host_artifacts.is_empty()
        })
        .ok_or_else(|| RustUnitExecutionBlocker {
            class: "missing-dependency-producer".to_string(),
            message: format!("no supported producer lib unit for dependency package {}", dependency.package_id),
        })?;
    debug_assert_eq!(producer.package_id, dependency.package_id);
    Ok(RustUnitDependencyChain {
        consumer,
        dependency,
        producer,
    })
}

struct DependencyChainDelegate<'a> {
    chain: RustUnitDependencyChain<'a>,
    producer_artifact: Option<PathBuf>,
    executions: Vec<RustUnitExecutionReceipt>,
}

impl SelectedUnitExecutionDelegate for DependencyChainDelegate<'_> {
    fn expected_unit(&self, index: usize) -> Option<&RustUnitDerivationSummary> {
        match index {
            0 => Some(self.chain.producer),
            1 => Some(self.chain.consumer),
            _ => None,
        }
    }

    fn is_unit_supported(&self, unit: &RustUnitDerivationSummary, _index: usize) -> bool {
        is_supported_target_unit(unit)
    }

    fn bind_unit(
        &mut self,
        index: usize,
        selected: &RustUnitDerivationSummary,
    ) -> Result<Result<RustUnitDerivationSummary, RustUnitExecutionBlocker>, RunError> {
        if index == 0 {
            return Ok(Ok(selected.clone()));
        }
        let artifact = self.producer_artifact.as_ref().ok_or_else(|| {
            RunError::Internal("dependency chain consumer ran before producer artifact was recorded".to_string())
        })?;
        bind_dependency_artifact(selected, self.chain.dependency, artifact).map(Ok)
    }

    fn failure_blocker(
        &self,
        index: usize,
        selected: &RustUnitDerivationSummary,
        receipt: &RustUnitExecutionReceipt,
    ) -> Option<RustUnitExecutionBlocker> {
        if receipt.execution_status == "success" {
            return None;
        }
        if index == 0 {
            return Some(RustUnitExecutionBlocker {
                class: "dependency-producer-failed".to_string(),
                message: format!("producer unit {} did not produce a successful artifact", selected.unit_id),
            });
        }
        topology_unit_failed_blocker(
            receipt,
            "dependency-consumer-failed",
            format!("consumer unit {} did not execute successfully", selected.unit_id),
        )
    }

    fn record_success_outputs(
        &mut self,
        ctx: SelectedUnitSuccessContext<'_>,
    ) -> Result<Option<RustUnitExecutionBlocker>, RunError> {
        if ctx.index == 0 {
            match produced_library_artifact_path(ctx.bound, ctx.options)? {
                Ok(path) => self.producer_artifact = Some(path),
                Err(blocker) => return Ok(Some(blocker)),
            }
        }
        Ok(None)
    }

    fn executions(&self) -> &[RustUnitExecutionReceipt] {
        &self.executions
    }

    fn push_execution(&mut self, receipt: RustUnitExecutionReceipt) {
        self.executions.push(receipt);
    }

    fn metadata_runs(&self) -> &[BuildScriptMetadataRunReceipt] {
        &[]
    }

    fn last_metadata_run(&self) -> Option<&BuildScriptMetadataRunReceipt> {
        None
    }
}

pub(crate) fn execute_first_rust_unit_dependency_chain(
    graph: &UnitDerivationGraphSummary,
    options: &RustUnitExecutionOptions,
) -> Result<RustUnitDependencyChainExecutionReceipt, RunError> {
    debug_assert!(!options.rustc.as_os_str().is_empty());
    debug_assert!(!options.output_root.as_os_str().is_empty());
    if !graph.ready {
        return dependency_chain_receipt(
            "blocked",
            Vec::new(),
            Some(RustUnitExecutionBlocker {
                class: "unit-derivation-graph-blocked".to_string(),
                message:
                    "unit_derivation_graph is not ready; resolve planning blockers before dependency-chain execution"
                        .to_string(),
            }),
        );
    }
    let chain = match first_supported_rust_unit_dependency_chain(graph) {
        Ok(chain) => chain,
        Err(blocker) => return dependency_chain_receipt("blocked", Vec::new(), Some(blocker)),
    };
    let effects = match plan_selected_rust_unit_effects(&[chain.producer, chain.consumer]) {
        Ok(effects) => effects,
        Err(blocker) => return dependency_chain_receipt("blocked", Vec::new(), Some(blocker)),
    };
    let mut delegate = DependencyChainDelegate {
        chain,
        producer_artifact: None,
        executions: Vec::with_capacity(2),
    };
    let outcome = execute_selected_units_via_app(&effects, options, &mut delegate)?;
    if let Some(blocker) = outcome.blocker {
        return dependency_chain_receipt("blocked", delegate.executions, Some(blocker));
    }
    dependency_chain_receipt("success", delegate.executions, None)
}

fn validate_role_sensitive_artifact_graph(
    graph: &UnitDerivationGraphSummary,
    host_triple: &str,
) -> Option<RustUnitExecutionBlocker> {
    let core_units = graph
        .derivations
        .iter()
        .map(|unit| mantle_rust_plan_core::RoleValidationUnit {
            unit_id: &unit.unit_id,
            package_id: &unit.package_id,
            target_name: &unit.target_name,
            target_kind: &unit.target_kind,
            execution_kind: &unit.execution_kind,
            selected_triple: &unit.selected_triple,
            rustc_metadata_hash: &unit.rustc_metadata_hash,
            args: &unit.derivation.args,
            toolchain_policy_digest: unit
                .derivation
                .env
                .get(RUST_TOPOLOGY_TOOLCHAIN_POLICY_DIGEST_ENV)
                .map(String::as_str),
            dependency_artifacts: unit
                .dependency_artifacts
                .iter()
                .map(|dependency| mantle_rust_plan_core::RoleValidationDependency {
                    name: &dependency.name,
                    package_id: &dependency.package_id,
                    producer_unit_id: dependency.producer_unit_id.as_deref(),
                })
                .collect(),
            consumed_host_artifacts: unit
                .consumed_host_artifacts
                .iter()
                .map(|artifact| mantle_rust_plan_core::RoleValidationHostArtifact {
                    package_id: &artifact.package_id,
                    target_name: &artifact.target_name,
                    target_kind: &artifact.target_kind,
                    producer_unit_id: artifact.producer_unit_id.as_deref(),
                })
                .collect(),
        })
        .collect::<Vec<_>>();
    mantle_rust_plan_core::validate_role_sensitive_artifact_graph(
        &mantle_rust_plan_core::RoleSensitiveArtifactGraphRequest {
            host_triple,
            units: &core_units,
        },
    )
    .map(|blocker| RustUnitExecutionBlocker {
        class: blocker.code,
        message: blocker.message,
    })
}

fn selected_target_unit_indices(graph: &UnitDerivationGraphSummary) -> Result<Vec<usize>, RustUnitExecutionBlocker> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert_eq!(graph.derivation_count, graph.derivations.len());
    let mut selected_indices = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for (index, unit) in graph.derivations.iter().enumerate() {
        if !is_supported_target_unit(unit) {
            continue;
        }
        if !unit.consumed_host_artifacts.is_empty() {
            return Err(RustUnitExecutionBlocker {
                class: "unsupported-topology-shape".to_string(),
                message: format!(
                    "target topology execution does not yet support host/proc-macro/build-script artifacts for unit {}",
                    unit.unit_id
                ),
            });
        }
        selected_indices.push(index);
    }
    if selected_indices.is_empty() {
        return Err(RustUnitExecutionBlocker {
            class: "missing-supported-unit".to_string(),
            message: "unit_derivation_graph does not contain supported target lib/bin units".to_string(),
        });
    }
    Ok(selected_indices)
}

fn target_topology_execution_order(
    graph: &UnitDerivationGraphSummary,
    selected_indices: &[usize],
) -> Result<Vec<usize>, RustUnitExecutionBlocker> {
    debug_assert!(!selected_indices.is_empty());
    debug_assert!(selected_indices.iter().all(|index| *index < graph.derivations.len()));
    let selected_set = selected_indices.iter().copied().collect::<BTreeSet<_>>();
    let unit_indices_by_id = rust_unit_indices_by_id(graph);
    let mut lib_producers = BTreeMap::new();
    for index in selected_indices {
        let unit = &graph.derivations[*index];
        if unit.target_kind == "lib" {
            lib_producers.entry(unit.package_id.clone()).or_insert(*index);
        }
    }
    let mut edges = BTreeMap::<usize, Vec<usize>>::new();
    for index in selected_indices {
        let unit = &graph.derivations[*index];
        let mut dependencies = Vec::with_capacity(unit.dependency_artifacts.len());
        for dependency in &unit.dependency_artifacts {
            let producer_index =
                target_dependency_producer_index(dependency, graph, &unit_indices_by_id, &lib_producers)?;
            if !selected_set.contains(&producer_index) {
                return Err(RustUnitExecutionBlocker {
                    class: "missing-dependency-producer".to_string(),
                    message: format!(
                        "dependency producer for package {} is outside the selected target topology",
                        dependency.package_id
                    ),
                });
            }
            if producer_index != *index {
                dependencies.push(producer_index);
            }
        }
        dependencies.sort_unstable();
        dependencies.dedup();
        insert_btree_entry_with_bound(&mut edges, *index, dependencies, graph.derivations.len());
    }
    topologically_order_units(selected_indices, &edges, graph)
}

struct TargetTopologyDelegate<'a> {
    graph: &'a UnitDerivationGraphSummary,
    ordered_indices: &'a [usize],
    executions: Vec<RustUnitExecutionReceipt>,
    produced_artifacts: ProducedArtifactIndex,
}

impl SelectedUnitExecutionDelegate for TargetTopologyDelegate<'_> {
    fn expected_unit(&self, index: usize) -> Option<&RustUnitDerivationSummary> {
        self.ordered_indices.get(index).and_then(|unit_index| self.graph.derivations.get(*unit_index))
    }

    fn is_unit_supported(&self, unit: &RustUnitDerivationSummary, _index: usize) -> bool {
        is_supported_target_unit(unit)
    }

    fn bind_unit(
        &mut self,
        _index: usize,
        selected: &RustUnitDerivationSummary,
    ) -> Result<Result<RustUnitDerivationSummary, RustUnitExecutionBlocker>, RunError> {
        if selected.dependency_artifacts.is_empty() {
            return Ok(Ok(selected.clone()));
        }
        let mut executable_unit = match bind_all_dependency_artifacts_with_index(selected, &self.produced_artifacts) {
            Ok(bound) => bound,
            Err(blocker) => return Ok(Err(blocker)),
        };
        if let Err(blocker) =
            append_selected_dependency_search_paths(&mut executable_unit, self.graph, &self.produced_artifacts)
        {
            return Ok(Err(blocker));
        }
        Ok(Ok(executable_unit))
    }

    fn failure_blocker(
        &self,
        _index: usize,
        selected: &RustUnitDerivationSummary,
        receipt: &RustUnitExecutionReceipt,
    ) -> Option<RustUnitExecutionBlocker> {
        topology_unit_failed_blocker(
            receipt,
            "target-unit-failed",
            format!("target topology unit {} did not execute successfully", selected.unit_id),
        )
    }

    fn record_success_outputs(
        &mut self,
        ctx: SelectedUnitSuccessContext<'_>,
    ) -> Result<Option<RustUnitExecutionBlocker>, RunError> {
        if ctx.selected.target_kind == "lib" {
            match produced_library_artifact_path(ctx.bound, ctx.options)? {
                Ok(path) => self.produced_artifacts.record_unit(ctx.selected, path),
                Err(blocker) => return Ok(Some(blocker)),
            }
        }
        Ok(None)
    }

    fn executions(&self) -> &[RustUnitExecutionReceipt] {
        &self.executions
    }

    fn push_execution(&mut self, receipt: RustUnitExecutionReceipt) {
        self.executions.push(receipt);
    }

    fn metadata_runs(&self) -> &[BuildScriptMetadataRunReceipt] {
        &[]
    }

    fn last_metadata_run(&self) -> Option<&BuildScriptMetadataRunReceipt> {
        None
    }
}

fn execute_target_topology_order(
    graph: &UnitDerivationGraphSummary,
    options: &RustUnitExecutionOptions,
    ordered_indices: Vec<usize>,
) -> Result<RustUnitTargetTopologyExecutionReceipt, RunError> {
    debug_assert!(ordered_indices.iter().all(|index| *index < graph.derivations.len()));
    debug_assert!(!ordered_indices.is_empty());
    let selected = ordered_indices.iter().map(|index| &graph.derivations[*index]).collect::<Vec<_>>();
    let effects = match plan_selected_rust_unit_effects(&selected) {
        Ok(effects) => effects,
        Err(blocker) => return target_topology_receipt("blocked", Vec::new(), Some(blocker)),
    };
    let mut delegate = TargetTopologyDelegate {
        graph,
        ordered_indices: &ordered_indices,
        executions: Vec::with_capacity(ordered_indices.len()),
        produced_artifacts: ProducedArtifactIndex::default(),
    };
    let outcome = execute_selected_units_via_app(&effects, options, &mut delegate)?;
    if let Some(blocker) = outcome.blocker {
        return target_topology_receipt("blocked", delegate.executions, Some(blocker));
    }
    target_topology_receipt("success", delegate.executions, None)
}

pub(crate) fn execute_rust_target_unit_topology(
    graph: &UnitDerivationGraphSummary,
    options: &RustUnitExecutionOptions,
) -> Result<RustUnitTargetTopologyExecutionReceipt, RunError> {
    debug_assert!(!options.rustc.as_os_str().is_empty());
    debug_assert!(!options.output_root.as_os_str().is_empty());
    if !graph.ready {
        return target_topology_receipt(
            "blocked",
            Vec::new(),
            Some(RustUnitExecutionBlocker {
                class: "unit-derivation-graph-blocked".to_string(),
                message:
                    "unit_derivation_graph is not ready; resolve planning blockers before target-topology execution"
                        .to_string(),
            }),
        );
    }
    if let Some(blocker) = validate_role_sensitive_artifact_graph(graph, &host_target_triple()) {
        return target_topology_receipt("blocked", Vec::new(), Some(blocker));
    }
    let selected_indices = match selected_target_unit_indices(graph) {
        Ok(indices) => indices,
        Err(blocker) => return target_topology_receipt("blocked", Vec::new(), Some(blocker)),
    };
    let ordered_indices = match target_topology_execution_order(graph, &selected_indices) {
        Ok(indices) => indices,
        Err(blocker) => return target_topology_receipt("blocked", Vec::new(), Some(blocker)),
    };
    execute_target_topology_order(graph, options, ordered_indices)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HostDependencyTopologyPlan {
    target_dependency_indices: BTreeSet<usize>,
    host_edges: BTreeMap<usize, Vec<usize>>,
}

fn rust_unit_indices_by_id(graph: &UnitDerivationGraphSummary) -> BTreeMap<String, usize> {
    let mut indices = BTreeMap::new();
    for (index, unit) in graph.derivations.iter().enumerate() {
        insert_btree_entry_with_bound(&mut indices, unit.unit_id.clone(), index, graph.derivations.len());
    }
    indices
}

fn target_dependency_producer_index(
    dependency: &RustDependencyArtifact,
    graph: &UnitDerivationGraphSummary,
    unit_indices_by_id: &BTreeMap<String, usize>,
    lib_producers: &BTreeMap<String, usize>,
) -> Result<usize, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if let Some(producer_unit_id) = &dependency.producer_unit_id {
        let Some(index) = unit_indices_by_id.get(producer_unit_id).copied() else {
            return Err(RustUnitExecutionBlocker {
                class: "missing-dependency-producer".to_string(),
                message: format!(
                    "no selected producer unit {producer_unit_id} for dependency package {}",
                    dependency.package_id
                ),
            });
        };
        let producer = &graph.derivations[index];
        if is_supported_target_unit(producer)
            || is_supported_host_unit(producer)
            || is_supported_host_dependency_unit(producer)
        {
            return Ok(index);
        }
        return Err(RustUnitExecutionBlocker {
            class: "unsupported-dependency-producer".to_string(),
            message: format!(
                "selected producer unit {} for dependency package {} is not a supported Rust unit",
                producer_unit_id, dependency.package_id
            ),
        });
    }
    lib_producers.get(&dependency.package_id).copied().ok_or_else(|| RustUnitExecutionBlocker {
        class: "missing-dependency-producer".to_string(),
        message: format!("no supported producer lib unit for dependency package {}", dependency.package_id),
    })
}

fn plan_host_dependency_topology(
    host_indices: &[usize],
    lib_producers: &BTreeMap<String, usize>,
    proc_macro_producers: &BTreeMap<String, usize>,
    target_edges: &BTreeMap<usize, Vec<usize>>,
    graph: &UnitDerivationGraphSummary,
) -> Result<HostDependencyTopologyPlan, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let unit_indices_by_id = rust_unit_indices_by_id(graph);
    let mut target_dependency_indices = BTreeSet::new();
    let mut host_edges = BTreeMap::<usize, Vec<usize>>::new();
    for index in host_indices {
        let unit = &graph.derivations[*index];
        let mut host_dependencies = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
        for dependency in &unit.dependency_artifacts {
            if let Some(producer_unit_id) = &dependency.producer_unit_id {
                let Some(producer_index) = unit_indices_by_id.get(producer_unit_id).copied() else {
                    return Err(RustUnitExecutionBlocker {
                        class: "missing-host-dependency-producer".to_string(),
                        message: format!(
                            "no selected producer unit {} for host dependency package {}",
                            producer_unit_id, dependency.package_id
                        ),
                    });
                };
                let producer = &graph.derivations[producer_index];
                if is_supported_target_unit(producer) || is_supported_host_dependency_unit(producer) {
                    collect_target_dependencies(producer_index, target_edges, &mut target_dependency_indices);
                    host_dependencies.push(producer_index);
                    continue;
                }
                if is_supported_host_unit(producer) {
                    if producer_index != *index {
                        host_dependencies.push(producer_index);
                    }
                    continue;
                }
                return Err(RustUnitExecutionBlocker {
                    class: "unsupported-host-dependency-producer".to_string(),
                    message: format!(
                        "selected producer unit {} for host dependency package {} is not supported",
                        producer_unit_id, dependency.package_id
                    ),
                });
            }
            if let Some(producer_index) = lib_producers.get(&dependency.package_id).copied() {
                collect_target_dependencies(producer_index, target_edges, &mut target_dependency_indices);
                host_dependencies.push(producer_index);
                continue;
            }
            if let Some(producer_index) = proc_macro_producers.get(&dependency.package_id).copied() {
                if producer_index != *index {
                    host_dependencies.push(producer_index);
                }
                continue;
            }
            return Err(RustUnitExecutionBlocker {
                class: "missing-host-dependency-producer".to_string(),
                message: format!(
                    "no supported host dependency lib or proc-macro host producer for host dependency package {}",
                    dependency.package_id
                ),
            });
        }
        host_dependencies.sort_unstable();
        host_dependencies.dedup();
        insert_btree_entry_with_bound(&mut host_edges, *index, host_dependencies, graph.derivations.len());
    }
    Ok(HostDependencyTopologyPlan {
        target_dependency_indices,
        host_edges,
    })
}

fn collect_target_dependencies(index: usize, edges: &BTreeMap<usize, Vec<usize>>, collected: &mut BTreeSet<usize>) {
    let edge_count = edges.values().fold(0usize, |count, dependencies| count.saturating_add(dependencies.len()));
    let traversal_steps = edge_count.saturating_add(1);
    let mut pending = Vec::with_capacity(traversal_steps);
    pending.push(index);
    for _ in 0..traversal_steps {
        let Some(current) = pending.pop() else {
            return;
        };
        if !collected.insert(current) {
            continue;
        }
        if let Some(dependencies) = edges.get(&current) {
            pending.extend(dependencies.iter().copied());
        }
    }
}

struct CombinedTopologyOrderInputs<'a> {
    target_indices: &'a [usize],
    host_indices: &'a [usize],
    lib_producers: &'a BTreeMap<String, usize>,
    host_producers: &'a BTreeMap<String, usize>,
    proc_macro_producers: &'a BTreeMap<String, usize>,
    target_edges: &'a BTreeMap<usize, Vec<usize>>,
    graph: &'a UnitDerivationGraphSummary,
}

#[derive(Debug)]
struct CombinedUnitTopology {
    ordered_indices: Vec<usize>,
    dependency_indices: BTreeMap<usize, Vec<usize>>,
}

fn plan_combined_unit_topology(
    inputs: CombinedTopologyOrderInputs<'_>,
) -> Result<CombinedUnitTopology, RustUnitExecutionBlocker> {
    debug_assert!(inputs.host_producers.len() <= inputs.graph.derivations.len());
    let host_dependency_plan = plan_host_dependency_topology(
        inputs.host_indices,
        inputs.lib_producers,
        inputs.proc_macro_producers,
        inputs.target_edges,
        inputs.graph,
    )?;
    let target_indices = inputs.target_indices;
    let host_indices = inputs.host_indices;
    let target_edges = inputs.target_edges;
    let graph = inputs.graph;
    let mut combined_edges = target_edges.clone();
    for index in &host_dependency_plan.target_dependency_indices {
        debug_assert!(combined_edges.contains_key(index));
    }
    for (index, deps) in host_dependency_plan.host_edges {
        combined_edges.entry(index).or_default().extend(deps);
    }
    let build_metadata_producers = build_script_metadata_producers(graph, host_indices);
    let participant_indices = combined_topology_participant_indices(host_indices, target_indices, target_edges);
    for index in &participant_indices {
        let unit = &graph.derivations[*index];
        for metadata_dependency in &unit.metadata_dependencies {
            let producer_index = select_build_script_metadata_producer_index(
                unit,
                metadata_dependency,
                &build_metadata_producers,
                graph,
            )?;
            if producer_index != *index {
                combined_edges.entry(*index).or_default().push(producer_index);
            }
        }
    }
    for index in &participant_indices {
        let unit = &graph.derivations[*index];
        for host_artifact in &unit.consumed_host_artifacts {
            let Some(producer_index) = host_artifact_producer_index(host_indices, graph, host_artifact) else {
                return Err(RustUnitExecutionBlocker {
                    class: "missing-host-artifact-producer".to_string(),
                    message: format!(
                        "no supported {} host producer unit for host artifact package {}",
                        host_artifact.target_kind, host_artifact.package_id
                    ),
                });
            };
            if producer_index != *index {
                combined_edges.entry(*index).or_default().push(producer_index);
            }
        }
    }
    for deps in combined_edges.values_mut() {
        deps.sort_unstable();
        deps.dedup();
    }

    let ordered_indices = topologically_order_units(&participant_indices, &combined_edges, graph)?;
    Ok(CombinedUnitTopology {
        ordered_indices,
        dependency_indices: combined_edges,
    })
}

fn combined_topology_participant_indices(
    host_indices: &[usize],
    target_indices: &[usize],
    target_edges: &BTreeMap<usize, Vec<usize>>,
) -> Vec<usize> {
    let mut indices = BTreeSet::new();
    indices.extend(host_indices.iter().copied());
    indices.extend(target_indices.iter().copied());
    indices.extend(target_edges.keys().copied());
    for deps in target_edges.values() {
        indices.extend(deps.iter().copied());
    }
    indices.into_iter().collect()
}

fn build_script_metadata_producers(
    graph: &UnitDerivationGraphSummary,
    host_indices: &[usize],
) -> BuildScriptMetadataProducerIndex {
    let mut producers = BuildScriptMetadataProducerIndex::default();
    for index in host_indices {
        let unit = &graph.derivations[*index];
        if unit.target_kind == "custom-build" {
            producers.by_unit_id.insert(unit.unit_id.clone(), *index);
            let package_producers = producers.by_package.entry(unit.package_id.clone()).or_default();
            if !package_producers.contains(index) {
                package_producers.push(*index);
            }
            package_producers.sort_unstable();
        }
    }
    producers
}

fn select_build_script_metadata_producer_index(
    unit: &RustUnitDerivationSummary,
    metadata_dependency: &BuildScriptMetadataDependency,
    producers: &BuildScriptMetadataProducerIndex,
    graph: &UnitDerivationGraphSummary,
) -> Result<usize, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if let Some(producer_unit_id) = &metadata_dependency.producer_unit_id {
        return producers.by_unit_id.get(producer_unit_id).copied().ok_or_else(|| RustUnitExecutionBlocker {
            class: "missing-build-script-metadata-producer".to_string(),
            message: format!(
                "unit {} requires selected build-script metadata producer {} for linked dependency package {}",
                unit.unit_id, producer_unit_id, metadata_dependency.package_id
            ),
        });
    }
    let candidates = producers.by_package.get(&metadata_dependency.package_id).cloned().unwrap_or_default();
    let candidates = collapse_build_script_alias_producer_candidates(candidates, graph);
    match candidates.as_slice() {
        [] => Err(RustUnitExecutionBlocker {
            class: "missing-build-script-metadata-producer".to_string(),
            message: format!(
                "no supported build-script metadata producer for linked dependency package {}",
                metadata_dependency.package_id
            ),
        }),
        [candidate] => Ok(*candidate),
        _ => Err(RustUnitExecutionBlocker {
            class: "ambiguous-build-script-metadata-producer".to_string(),
            message: format!(
                "unit {} linked metadata dependency package {} has {} candidate custom-build producers: {}",
                unit.unit_id,
                metadata_dependency.package_id,
                candidates.len(),
                candidates
                    .iter()
                    .map(|index| graph.derivations[*index].unit_id.clone())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        }),
    }
}

fn collapse_build_script_alias_producer_candidates(
    candidates: Vec<usize>,
    graph: &UnitDerivationGraphSummary,
) -> Vec<usize> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut alias_candidates_by_name = BTreeMap::<String, Vec<usize>>::new();
    let mut collapsed_candidates = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for index in candidates {
        let unit = &graph.derivations[index];
        if is_build_script_target_alias(&unit.target_name) {
            alias_candidates_by_name.entry(build_script_alias_name(unit)).or_default().push(index);
        } else {
            collapsed_candidates.push(index);
        }
    }
    if should_collapse_build_script_alias_groups(&alias_candidates_by_name) {
        if let Some(candidate) = preferred_build_script_alias_producer_candidate(&alias_candidates_by_name, graph) {
            collapsed_candidates.push(candidate);
        }
    } else {
        collapsed_candidates.extend(alias_candidates_by_name.into_values().flatten());
    }
    collapsed_candidates.sort_unstable();
    collapsed_candidates.dedup();
    collapsed_candidates
}

fn should_collapse_build_script_alias_groups<T>(alias_groups: &BTreeMap<String, Vec<T>>) -> bool {
    alias_groups.len() > UNIQUE_CANDIDATE_COUNT
        && alias_groups.values().all(|candidates| candidates.len() == UNIQUE_CANDIDATE_COUNT)
}

fn preferred_build_script_alias_producer_candidate(
    alias_candidates_by_name: &BTreeMap<String, Vec<usize>>,
    graph: &UnitDerivationGraphSummary,
) -> Option<usize> {
    alias_candidates_by_name
        .values()
        .filter_map(|candidates| candidates.first().copied())
        .min_by_key(|index| {
            let unit = &graph.derivations[*index];
            (build_script_alias_preference(&build_script_alias_name(unit)), unit.unit_id.clone())
        })
}

fn build_script_alias_name(unit: &RustUnitDerivationSummary) -> String {
    if unit.unit_id.contains(":build-script-main:custom-build:") {
        return BUILD_SCRIPT_MAIN_TARGET_NAME.to_string();
    }
    if unit.unit_id.contains(":build-script-build:custom-build:") {
        return BUILD_SCRIPT_TARGET_NAME.to_string();
    }
    unit.target_name.clone()
}

fn is_build_script_target_alias(target_name: &str) -> bool {
    target_name == BUILD_SCRIPT_TARGET_NAME || target_name == BUILD_SCRIPT_MAIN_TARGET_NAME
}

fn build_script_alias_preference(target_name: &str) -> u8 {
    if target_name == BUILD_SCRIPT_TARGET_NAME {
        return 0;
    }
    1
}

fn host_artifact_producer_index(
    host_indices: &[usize],
    graph: &UnitDerivationGraphSummary,
    host_artifact: &RustHostArtifact,
) -> Option<usize> {
    if let Some(producer_unit_id) = &host_artifact.producer_unit_id {
        return host_indices.iter().copied().find(|index| graph.derivations[*index].unit_id == *producer_unit_id);
    }
    host_indices.iter().copied().find(|index| {
        let unit = &graph.derivations[*index];
        unit.package_id == host_artifact.package_id
            && unit.target_kind == host_artifact.target_kind
            && rust_crate_name(&unit.target_name) == rust_crate_name(&host_artifact.target_name)
    })
}

struct CombinedTopologyIndices {
    host: Vec<usize>,
    host_dependencies: Vec<usize>,
    target: Vec<usize>,
}

struct CombinedTopologyProducers {
    host: BTreeMap<String, usize>,
    proc_macro: BTreeMap<String, usize>,
    target_lib: BTreeMap<String, usize>,
    host_dependency_lib: BTreeMap<String, usize>,
}

fn combined_topology_indices(
    graph: &UnitDerivationGraphSummary,
) -> Result<CombinedTopologyIndices, RustUnitExecutionBlocker> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert_eq!(graph.derivation_count, graph.derivations.len());
    let host = graph
        .derivations
        .iter()
        .enumerate()
        .filter_map(|(index, unit)| is_supported_host_unit(unit).then_some(index))
        .collect::<Vec<_>>();
    let host_dependencies = graph
        .derivations
        .iter()
        .enumerate()
        .filter_map(|(index, unit)| is_supported_host_dependency_unit(unit).then_some(index))
        .collect::<Vec<_>>();
    let target = graph
        .derivations
        .iter()
        .enumerate()
        .filter_map(|(index, unit)| is_supported_target_unit(unit).then_some(index))
        .collect::<Vec<_>>();
    if target.is_empty() {
        return Err(RustUnitExecutionBlocker {
            class: "missing-supported-unit".to_string(),
            message: "unit_derivation_graph does not contain supported target lib/bin units".to_string(),
        });
    }
    Ok(CombinedTopologyIndices {
        host,
        host_dependencies,
        target,
    })
}

fn combined_topology_producers(
    graph: &UnitDerivationGraphSummary,
    indices: &CombinedTopologyIndices,
) -> Result<CombinedTopologyProducers, RustUnitExecutionBlocker> {
    debug_assert!(!indices.target.is_empty());
    debug_assert!(indices.target.iter().all(|index| *index < graph.derivations.len()));
    let mut host = BTreeMap::<String, usize>::new();
    let mut proc_macro = BTreeMap::<String, usize>::new();
    for index in &indices.host {
        let unit = &graph.derivations[*index];
        host.entry(unit.package_id.clone()).or_insert(*index);
        if unit.target_kind == "proc-macro" {
            proc_macro.entry(unit.package_id.clone()).or_insert(*index);
        }
    }
    for index in &indices.target {
        let unit = &graph.derivations[*index];
        for artifact in &unit.consumed_host_artifacts {
            if !host.contains_key(&artifact.package_id) {
                return Err(RustUnitExecutionBlocker {
                    class: "missing-host-artifact-producer".to_string(),
                    message: format!(
                        "no supported host producer unit for host artifact package {}",
                        artifact.package_id
                    ),
                });
            }
        }
    }
    let target_lib = indices
        .target
        .iter()
        .filter_map(|index| {
            let unit = &graph.derivations[*index];
            (unit.target_kind == "lib").then(|| (unit.package_id.clone(), *index))
        })
        .collect();
    let host_dependency_lib = indices
        .host_dependencies
        .iter()
        .filter_map(|index| {
            let unit = &graph.derivations[*index];
            (unit.target_kind == "lib").then(|| (unit.package_id.clone(), *index))
        })
        .collect();
    Ok(CombinedTopologyProducers {
        host,
        proc_macro,
        target_lib,
        host_dependency_lib,
    })
}

fn combined_topology_target_edges(
    graph: &UnitDerivationGraphSummary,
    indices: &CombinedTopologyIndices,
    producers: &CombinedTopologyProducers,
) -> Result<BTreeMap<usize, Vec<usize>>, RustUnitExecutionBlocker> {
    debug_assert!(!indices.target.is_empty());
    debug_assert!(indices.host_dependencies.iter().all(|index| *index < graph.derivations.len()));
    let selected_targets = indices.target.iter().copied().collect::<BTreeSet<_>>();
    let selected_host_dependencies = indices.host_dependencies.iter().copied().collect::<BTreeSet<_>>();
    let unit_indices_by_id = rust_unit_indices_by_id(graph);
    let mut edges = BTreeMap::<usize, Vec<usize>>::new();
    for index in &indices.target {
        let unit = &graph.derivations[*index];
        let mut dependencies = Vec::with_capacity(unit.dependency_artifacts.len());
        for dependency in &unit.dependency_artifacts {
            let producer_index =
                match target_dependency_producer_index(dependency, graph, &unit_indices_by_id, &producers.target_lib) {
                    Ok(index) => index,
                    Err(_blocker)
                        if dependency.producer_unit_id.is_none()
                            && producers.host.contains_key(&dependency.package_id) =>
                    {
                        continue;
                    }
                    Err(blocker) => return Err(blocker),
                };
            if selected_targets.contains(&producer_index) && producer_index != *index {
                dependencies.push(producer_index);
            }
        }
        dependencies.sort_unstable();
        dependencies.dedup();
        insert_btree_entry_with_bound(&mut edges, *index, dependencies, graph.derivations.len());
    }
    for index in &indices.host_dependencies {
        let unit = &graph.derivations[*index];
        let mut dependencies = Vec::with_capacity(unit.dependency_artifacts.len());
        for dependency in &unit.dependency_artifacts {
            let producer_index = target_dependency_producer_index(
                dependency,
                graph,
                &unit_indices_by_id,
                &producers.host_dependency_lib,
            )?;
            if selected_host_dependencies.contains(&producer_index) && producer_index != *index {
                dependencies.push(producer_index);
            }
        }
        dependencies.sort_unstable();
        dependencies.dedup();
        insert_btree_entry_with_bound(&mut edges, *index, dependencies, graph.derivations.len());
    }
    Ok(edges)
}

fn combined_unit_topology(
    graph: &UnitDerivationGraphSummary,
) -> Result<CombinedUnitTopology, RustUnitExecutionBlocker> {
    let indices = combined_topology_indices(graph)?;
    let producers = combined_topology_producers(graph, &indices)?;
    let edges = combined_topology_target_edges(graph, &indices, &producers)?;
    plan_combined_unit_topology(CombinedTopologyOrderInputs {
        target_indices: &indices.target,
        host_indices: &indices.host,
        lib_producers: &producers.host_dependency_lib,
        host_producers: &producers.host,
        proc_macro_producers: &producers.proc_macro,
        target_edges: &edges,
        graph,
    })
}

#[derive(Default)]
struct RustUnitTopologyExecutionState {
    executions: Vec<RustUnitExecutionReceipt>,
    metadata_runs: Vec<BuildScriptMetadataRunReceipt>,
    target_artifacts: ProducedArtifactIndex,
    host_dependency_artifacts: ProducedArtifactIndex,
    host_artifacts: ProducedHostArtifactIndex,
    proc_macro_artifacts: ProducedArtifactIndex,
    build_script_metadata: ProducedBuildScriptMetadataIndex,
}

fn topology_unit_failed_blocker(
    receipt: &RustUnitExecutionReceipt,
    class: &str,
    message: String,
) -> Option<RustUnitExecutionBlocker> {
    if receipt.execution_status == "success" {
        return None;
    }
    Some(receipt.blocker.clone().unwrap_or_else(|| RustUnitExecutionBlocker {
        class: class.to_string(),
        message,
    }))
}

struct TopologyUnitExecutionInputs<'a> {
    options: &'a RustUnitExecutionOptions,
    unit: &'a RustUnitDerivationSummary,
    state: &'a mut RustUnitTopologyExecutionState,
}

fn record_host_topology_outputs(
    inputs: &mut TopologyUnitExecutionInputs<'_>,
    executable: &RustUnitDerivationSummary,
    output_path: PathBuf,
    admission: Option<&BuildScriptAdmissionContext<'_>>,
    process_attempts: &mut Vec<mantle_rust_plan_app::ProcessAttempt>,
    cache: mantle_rust_plan_app::CacheObservation,
    postprocess_failure: &mut Option<mantle_rust_plan_app::BuildScriptPostprocessFailure>,
) -> Result<Option<RustUnitExecutionBlocker>, RunError> {
    debug_assert!(is_supported_host_unit(inputs.unit));
    debug_assert!(!inputs.unit.unit_id.is_empty());
    if inputs.unit.target_kind == "custom-build" {
        let Some(admission) = admission else {
            return Ok(Some(RustUnitExecutionBlocker {
                class: "missing-compiler-observation".to_string(),
                message: format!(
                    "custom-build unit {} has no admitted compiler execution or restored artifact",
                    inputs.unit.unit_id
                ),
            }));
        };
        let execution = run_build_script_metadata(executable, inputs.options, &output_path, admission)?;
        if execution.metadata_parse_failed
            && matches!(
                cache,
                mantle_rust_plan_app::CacheObservation::ReusedOutput
                    | mantle_rust_plan_app::CacheObservation::RestoredLocal
                    | mantle_rust_plan_app::CacheObservation::RestoredShared
            )
        {
            let attempt =
                execution.process_attempt.as_ref().expect("admitted cached build script has a process attempt");
            let blocker = execution.receipt.as_ref().expect_err("failed metadata parser has a blocker");
            *postprocess_failure = Some(mantle_rust_plan_app::BuildScriptPostprocessFailure {
                effect_id: attempt.effect.facts.effect_id.clone(),
                unit_id: attempt.effect.facts.unit_id.clone(),
                script_resolved_blake3: attempt.effect.resolved_blake3.clone(),
                blocker_class: blocker.class.clone(),
            });
        }
        if let Some(attempt) = execution.process_attempt {
            process_attempts.push(attempt);
        }
        match execution.receipt {
            Ok(metadata_run) => {
                inputs
                    .state
                    .build_script_metadata
                    .record_unit(inputs.unit, build_script_metadata_from_run(&metadata_run));
                inputs.state.metadata_runs.push(metadata_run);
            }
            Err(blocker) => return Ok(Some(blocker)),
        }
    }
    if inputs.unit.target_kind == "proc-macro" {
        inputs.state.proc_macro_artifacts.record_unit(inputs.unit, output_path.clone());
    }
    inputs.state.host_artifacts.record_unit(inputs.unit, output_path);
    Ok(None)
}

// The Cargo/workspace adapter supplies the already selected derivations. Only
// producer unit IDs are topology edges; source and toolchain inputs are opaque
// identities, and the native rank preserves the accepted stable tie-break.
fn existing_topology_unit_facts(
    graph: &UnitDerivationGraphSummary,
    topology: &CombinedUnitTopology,
) -> Result<Vec<mantle_rust_plan_core::ExistingUnitFacts>, RustUnitExecutionBlocker> {
    let mut units = Vec::with_capacity(topology.ordered_indices.len());
    for (rank, index) in topology.ordered_indices.iter().copied().enumerate() {
        let execution_order = u32::try_from(rank).map_err(|_| RustUnitExecutionBlocker {
            class: "unit-limit".to_string(),
            message: "selected Rust unit topology exceeds the execution order bound".to_string(),
        })?;
        let unit = &graph.derivations[index];
        let mut dependency_unit_ids = topology
            .dependency_indices
            .get(&index)
            .into_iter()
            .flatten()
            .map(|producer_index| graph.derivations[*producer_index].unit_id.clone())
            .collect::<Vec<_>>();
        dependency_unit_ids.sort_unstable();
        units.push(existing_rust_unit_facts(unit, dependency_unit_ids, execution_order));
    }
    Ok(units)
}
fn existing_rust_unit_facts(
    unit: &RustUnitDerivationSummary,
    dependency_unit_ids: Vec<String>,
    execution_order: u32,
) -> mantle_rust_plan_core::ExistingUnitFacts {
    mantle_rust_plan_core::ExistingUnitFacts {
        unit_id: unit.unit_id.clone(),
        package_id: unit.package_id.clone(),
        target_name: unit.target_name.clone(),
        target_kind: unit.target_kind.clone(),
        execution_kind: unit.execution_kind.clone(),
        dependency_unit_ids,
        arguments: unit.derivation.args.clone(),
        environment: unit.derivation.env.iter().map(|(key, value)| (key.clone(), value.clone())).collect(),
        input_identities: unit.derivation.inputs.clone(),
        expected_outputs: unit.derivation.outputs.clone(),
        execution_order,
    }
}

// A specialised CLI surface first selects its actual producer/consumer units.
// Edges refer only to selected producer IDs; other artifacts remain external
// inputs whose bytes are observed during execution preparation.
fn plan_selected_rust_unit_effects(
    selected: &[&RustUnitDerivationSummary],
) -> Result<Vec<mantle_rust_plan_core::ExistingUnitEffect>, RustUnitExecutionBlocker> {
    let selected_ids = selected.iter().map(|unit| unit.unit_id.as_str()).collect::<BTreeSet<_>>();
    let mut facts = Vec::with_capacity(selected.len());
    for (rank, unit) in selected.iter().copied().enumerate() {
        let execution_order = u32::try_from(rank).map_err(|_| RustUnitExecutionBlocker {
            class: "unit-limit".to_string(),
            message: "selected Rust unit topology exceeds the execution order bound".to_string(),
        })?;
        let mut producers = BTreeSet::new();
        for dependency in &unit.dependency_artifacts {
            if let Some(id) = dependency.producer_unit_id.as_ref().filter(|id| selected_ids.contains(id.as_str())) {
                producers.insert(id.clone());
            } else if dependency.producer_unit_id.is_none() {
                let matches = selected.iter().filter(|producer| {
                    producer.unit_id != unit.unit_id
                        && producer.package_id == dependency.package_id
                        && producer.target_kind == "lib"
                        && (producer.execution_kind == unit.execution_kind
                            || unit.execution_kind == HOST_EXECUTION_KIND
                                && producer.execution_kind == HOST_DEPENDENCY_EXECUTION_KIND)
                });
                let mut matches = matches.peekable();
                if let Some(producer) = matches.next() {
                    if matches.peek().is_some() {
                        return Err(RustUnitExecutionBlocker {
                            class: "ambiguous-dependency-producer".to_string(),
                            message: format!(
                                "selected dependency package {} has multiple lib producers",
                                dependency.package_id
                            ),
                        });
                    }
                    producers.insert(producer.unit_id.clone());
                }
            }
        }
        for artifact in &unit.consumed_host_artifacts {
            if let Some(id) = artifact.producer_unit_id.as_ref().filter(|id| selected_ids.contains(id.as_str())) {
                producers.insert(id.clone());
            } else if artifact.producer_unit_id.is_none() {
                let mut matches = selected.iter().filter(|producer| {
                    producer.unit_id != unit.unit_id
                        && producer.package_id == artifact.package_id
                        && producer.target_name == artifact.target_name
                        && producer.target_kind == artifact.target_kind
                });
                if let Some(producer) = matches.next() {
                    if matches.next().is_some() {
                        return Err(RustUnitExecutionBlocker {
                            class: "ambiguous-host-artifact-producer".to_string(),
                            message: format!(
                                "host artifact package {} has multiple selected producers",
                                artifact.package_id
                            ),
                        });
                    }
                    producers.insert(producer.unit_id.clone());
                }
            }
        }
        for dependency in &unit.metadata_dependencies {
            if let Some(id) = dependency.producer_unit_id.as_ref().filter(|id| selected_ids.contains(id.as_str())) {
                producers.insert(id.clone());
            } else if dependency.producer_unit_id.is_none() {
                let mut matches = selected.iter().filter(|producer| {
                    producer.unit_id != unit.unit_id
                        && producer.package_id == dependency.package_id
                        && producer.target_kind == "custom-build"
                });
                if let Some(producer) = matches.next() {
                    if matches.next().is_some() {
                        return Err(RustUnitExecutionBlocker {
                            class: "ambiguous-build-script-producer".to_string(),
                            message: format!(
                                "build-script metadata package {} has multiple selected producers",
                                dependency.package_id
                            ),
                        });
                    }
                    producers.insert(producer.unit_id.clone());
                }
            }
        }
        producers.remove(&unit.unit_id);
        facts.push(existing_rust_unit_facts(unit, producers.into_iter().collect(), execution_order));
    }
    let effects = mantle_rust_plan_app::plan_existing_unit_effects(facts).map_err(|blockers| {
        let blocker = &blockers[0];
        RustUnitExecutionBlocker {
            class: blocker.code.clone(),
            message: blocker.message.clone(),
        }
    })?;
    if effects.len() != selected.len()
        || effects.iter().zip(selected).any(|(effect, unit)| effect.unit_id.0 != unit.unit_id)
    {
        return Err(RustUnitExecutionBlocker {
            class: "selected-unit-order-mismatch".to_string(),
            message: "the selected execution order disagrees with the approved Rust unit effect order".to_string(),
        });
    }
    Ok(effects)
}

fn bind_selected_topology_derivation(
    graph: &UnitDerivationGraphSummary,
    unit: &RustUnitDerivationSummary,
    state: &RustUnitTopologyExecutionState,
) -> Result<RustUnitDerivationSummary, RustUnitExecutionBlocker> {
    let mut bound = bind_all_host_artifacts_with_index(unit, &state.host_artifacts)?;
    let bind_metadata_first = !is_supported_host_unit(unit);
    if bind_metadata_first {
        bound = bind_all_build_script_metadata_with_index(&bound, &state.build_script_metadata)?;
    }
    let mut dependency_artifacts = if is_supported_target_unit(unit) {
        state.target_artifacts.clone()
    } else {
        state.host_dependency_artifacts.clone()
    };
    dependency_artifacts.extend_from(&state.proc_macro_artifacts);
    if !bound.dependency_artifacts.is_empty() {
        bound = bind_all_dependency_artifacts_with_index(&bound, &dependency_artifacts)?;
    }
    if !unit.dependency_artifacts.is_empty() || !unit.consumed_host_artifacts.is_empty() {
        append_selected_dependency_search_paths(&mut bound, graph, &dependency_artifacts)?;
    }
    if !bind_metadata_first {
        bound = bind_all_build_script_metadata_with_index(&bound, &state.build_script_metadata)?;
    }
    Ok(bound)
}

#[cfg(unix)]
fn rust_process_word(value: &OsStr) -> mantle_rust_plan_core::ProcessWord {
    use std::os::unix::ffi::OsStrExt;
    match value.to_str() {
        Some(value) => mantle_rust_plan_core::ProcessWord::Utf8(value.to_string()),
        None => mantle_rust_plan_core::ProcessWord::Opaque {
            encoding: "unix-os-bytes".to_string(),
            bytes: value.as_bytes().to_vec(),
        },
    }
}

#[cfg(windows)]
fn rust_process_word(value: &OsStr) -> mantle_rust_plan_core::ProcessWord {
    use std::os::windows::ffi::OsStrExt;
    match value.to_str() {
        Some(value) => mantle_rust_plan_core::ProcessWord::Utf8(value.to_string()),
        None => mantle_rust_plan_core::ProcessWord::Opaque {
            encoding: "windows-wtf16le".to_string(),
            bytes: value.encode_wide().flat_map(u16::to_le_bytes).collect(),
        },
    }
}

#[cfg(not(any(unix, windows)))]
fn rust_process_word(value: &OsStr) -> mantle_rust_plan_core::ProcessWord {
    match value.to_str() {
        Some(value) => mantle_rust_plan_core::ProcessWord::Utf8(value.to_string()),
        None => mantle_rust_plan_core::ProcessWord::Opaque {
            encoding: "unsupported-os-encoding".to_string(),
            bytes: Vec::new(),
        },
    }
}

fn rust_os_word(word: &mantle_rust_plan_core::ProcessWord) -> Result<Cow<'_, OsStr>, RunError> {
    match word {
        mantle_rust_plan_core::ProcessWord::Utf8(value) => Ok(Cow::Borrowed(OsStr::new(value))),
        mantle_rust_plan_core::ProcessWord::Opaque { encoding, bytes } => {
            #[cfg(unix)]
            if encoding == "unix-os-bytes" {
                use std::os::unix::ffi::OsStrExt;
                return Ok(Cow::Borrowed(OsStr::from_bytes(bytes)));
            }
            #[cfg(windows)]
            if encoding == "windows-wtf16le" {
                use std::os::windows::ffi::OsStringExt;
                let units =
                    bytes.chunks_exact(2).map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]])).collect::<Vec<_>>();
                return Ok(Cow::Owned(OsString::from_wide(&units)));
            }
            Err(RunError::Internal(format!("unsupported Rust plan process word encoding: {encoding}")))
        }
    }
}

fn execute_admitted_rust_process(
    effect: &mantle_rust_plan_core::ResolvedUnitEffect,
    unit: &RustUnitDerivationSummary,
    compiler_policy_report: Option<&Path>,
    options: &RustUnitExecutionOptions,
) -> Result<std::process::Output, RunError> {
    if options.wait_diagnostics.is_some()
        && (effect.facts.unit_id.0 != unit.unit_id
            || (effect.facts.role == mantle_rust_plan_core::ProcessEffectRole::RustCompiler
                && effect.facts.executable != rust_process_word(options.rustc.as_os_str())))
    {
        return Err(RunError::Build(
            "native wait diagnostics require the exact admitted unit and selected direct compiler".into(),
        ));
    }
    if let Some(report_path) = compiler_policy_report
        && let Some(report_dir) = report_path.parent()
    {
        fs::create_dir_all(report_dir).map_err(|error| {
            RunError::Internal(format!("creating compiler-policy report directory {}: {error}", report_dir.display()))
        })?;
    }
    let executable = rust_os_word(&effect.facts.executable)?;
    let mut command = Command::new(&*executable);
    for arg in &effect.facts.arguments {
        command.arg(&*rust_os_word(arg)?);
    }
    command.env_clear();
    for (key, value) in &effect.facts.environment {
        command.env(key, &*rust_os_word(value)?);
    }
    if let Some(cwd) = &effect.facts.working_directory {
        command.current_dir(Path::new(&*rust_os_word(cwd)?));
    }
    let output = if let Some(runtime) = &options.wait_diagnostics {
        observed_native_output(command, effect, unit, runtime)
    } else {
        command.output()
    };
    output.map_err(|error| {
        if effect.facts.role == mantle_rust_plan_core::ProcessEffectRole::BuildScriptRun {
            RunError::Internal(format!("running build-script unit {}: {error}", unit.unit_id))
        } else {
            RunError::Internal(format!(
                "executing Rust compiler command {} for unit {}: {error}",
                Path::new(&*executable).display(),
                unit.unit_id,
            ))
        }
    })
}

fn topology_primary_process_facts(
    effect: &mantle_rust_plan_core::ExistingUnitEffect,
    unit: &RustUnitDerivationSummary,
    inputs: &RustUnitExecutionInputs,
    options: &RustUnitExecutionOptions,
    executions: &[RustUnitExecutionReceipt],
    metadata_runs: &[BuildScriptMetadataRunReceipt],
) -> Result<mantle_rust_plan_core::ResolvedUnitFacts, mantle_rust_plan_app::AdapterError> {
    use mantle_rust_plan_core::ProcessWord;
    let mut arguments = mantle_rust_plan_core::plan_native_runtime_arguments(&unit.derivation.args)
        .into_iter()
        .map(ProcessWord::Utf8)
        .collect::<Vec<_>>();
    let executable = if let Some(policy) = &inputs.compiler_policy_invocation {
        arguments.insert(0, rust_process_word(options.rustc.as_os_str()));
        rust_process_word(policy.executable.as_os_str())
    } else {
        rust_process_word(options.rustc.as_os_str())
    };
    arguments.push(ProcessWord::Utf8("--out-dir".to_string()));
    arguments.push(rust_process_word(inputs.output_dir.as_os_str()));
    let mut child_env = rust_topology_child_env(
        &unit.derivation.env,
        std::env::var_os(RUST_TOPOLOGY_TOOL_PATH_ENV),
        &inherited_rust_topology_compile_env(),
    );
    if let Some(policy) = &inputs.compiler_policy_invocation {
        for (key, value) in &policy.environment {
            child_env.insert(key.clone(), OsString::from(value));
        }
        child_env.insert(COMPILER_POLICY_ADAPTER_REPORT_ENV.to_string(), policy.report_path.as_os_str().to_os_string());
    }
    let mut input_identities = effect.input_identities.clone();
    for identity in &unit.derivation.inputs {
        if !input_identities.contains(identity) {
            input_identities.push(identity.clone());
        }
    }
    for artifact in inputs.dependency_artifact_digests.iter().chain(&inputs.host_artifact_digests) {
        if !input_identities.contains(&artifact.blake3) {
            input_identities.push(artifact.blake3.clone());
        }
    }
    let mut dependency_observations = Vec::with_capacity(effect.dependency_unit_ids.len());
    for producer_id in &effect.dependency_unit_ids {
        let digest = executions
            .iter()
            .rev()
            .find(|receipt| receipt.unit_id == producer_id.0)
            .and_then(|receipt| receipt.output_artifact_digests.first().map(|artifact| artifact.blake3.as_str()))
            .or_else(|| {
                metadata_runs
                    .iter()
                    .rev()
                    .find(|run| run.unit_id == producer_id.0)
                    .map(|run| run.metadata_digest_blake3.as_str())
            })
            .ok_or_else(|| {
                mantle_rust_plan_app::AdapterError::new(
                    "missing-producer-observation",
                    "selected producer has no observed output artifact identity",
                )
            })?;
        let identity = digest.to_string();
        input_identities.push(identity.clone());
        dependency_observations.push(mantle_rust_plan_core::ProducerArtifactObservation {
            producer_unit_id: producer_id.clone(),
            artifact_identity: identity,
        });
    }
    Ok(mantle_rust_plan_core::ResolvedUnitFacts {
        effect_id: effect.effect_id.clone(),
        unit_id: effect.unit_id.clone(),
        role: mantle_rust_plan_core::ProcessEffectRole::RustCompiler,
        attempt: 0,
        prior_attempt_identity: None,
        executable,
        toolchain_identity: inputs.toolchain.version_digest_blake3.clone(),
        arguments,
        environment: child_env.into_iter().map(|(key, value)| (key, rust_process_word(&value))).collect(),
        working_directory: rustc_source_root_from_remaps(&unit.derivation.args)
            .map(|path| rust_process_word(path.as_os_str())),
        input_identities,
        expected_outputs: effect.expected_outputs.clone(),
        dependency_observations,
    })
}

struct NativePreparedTopologyUnit {
    unit_index: usize,
    unit: RustUnitDerivationSummary,
    inputs: Option<RustUnitExecutionInputs>,
    effect_id: mantle_rust_plan_core::EffectId,
    unit_id: mantle_rust_plan_core::UnitId,
    process_attempts: Vec<mantle_rust_plan_app::ProcessAttempt>,
    restored_compiler: Option<mantle_rust_plan_core::RestoredCompilerArtifactObservation>,
}

struct SelectedUnitSuccessContext<'a> {
    index: usize,
    selected: &'a RustUnitDerivationSummary,
    bound: &'a RustUnitDerivationSummary,
    planned: &'a mantle_rust_plan_core::ExistingUnitEffect,
    options: &'a RustUnitExecutionOptions,
    cache: mantle_rust_plan_app::CacheObservation,
    primary: Option<&'a mantle_rust_plan_core::ResolvedUnitEffect>,
    restored_compiler: Option<&'a mantle_rust_plan_core::RestoredCompilerArtifactObservation>,
    process_attempts: &'a mut Vec<mantle_rust_plan_app::ProcessAttempt>,
    postprocess_failure: &'a mut Option<mantle_rust_plan_app::BuildScriptPostprocessFailure>,
}

trait SelectedUnitExecutionDelegate {
    fn expected_unit(&self, index: usize) -> Option<&RustUnitDerivationSummary>;
    fn is_unit_supported(&self, unit: &RustUnitDerivationSummary, index: usize) -> bool;
    fn bind_unit(
        &mut self,
        index: usize,
        selected: &RustUnitDerivationSummary,
    ) -> Result<Result<RustUnitDerivationSummary, RustUnitExecutionBlocker>, RunError>;
    fn failure_blocker(
        &self,
        index: usize,
        selected: &RustUnitDerivationSummary,
        receipt: &RustUnitExecutionReceipt,
    ) -> Option<RustUnitExecutionBlocker>;
    fn record_success_outputs(
        &mut self,
        ctx: SelectedUnitSuccessContext<'_>,
    ) -> Result<Option<RustUnitExecutionBlocker>, RunError>;
    fn executions(&self) -> &[RustUnitExecutionReceipt];
    fn push_execution(&mut self, receipt: RustUnitExecutionReceipt);
    fn metadata_runs(&self) -> &[BuildScriptMetadataRunReceipt];
    fn last_metadata_run(&self) -> Option<&BuildScriptMetadataRunReceipt>;
}

struct SelectedRustUnitExecutor<'a, D: SelectedUnitExecutionDelegate> {
    options: &'a RustUnitExecutionOptions,
    effect_index_by_id: BTreeMap<String, usize>,
    delegate: &'a mut D,
    blocker: Option<RustUnitExecutionBlocker>,
    error: Option<RunError>,
}

impl<D: SelectedUnitExecutionDelegate> SelectedRustUnitExecutor<'_, D> {
    fn capability_error(&mut self, error: RunError) -> mantle_rust_plan_app::AdapterError {
        self.error = Some(error);
        mantle_rust_plan_app::AdapterError::new(
            "unit-execution-failed",
            "Rust unit execution returned a capability failure",
        )
    }

    fn completed_observation(
        &self,
        effect_id: mantle_rust_plan_core::EffectId,
        unit_id: mantle_rust_plan_core::UnitId,
        receipt: Option<&RustUnitExecutionReceipt>,
        cache: mantle_rust_plan_app::CacheObservation,
        process_attempts: Vec<mantle_rust_plan_app::ProcessAttempt>,
    ) -> mantle_rust_plan_app::UnitExecutionResult {
        let blocked = self.blocker.is_some();
        let mut produced_artifacts = receipt
            .filter(|receipt| receipt.execution_status == "success")
            .map(|receipt| {
                receipt.output_artifact_digests.iter().map(|artifact| artifact.blake3.clone()).collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if let Some(metadata) = self.delegate.last_metadata_run().filter(|metadata| metadata.unit_id == unit_id.0) {
            produced_artifacts.push(metadata.metadata_digest_blake3.clone());
            produced_artifacts.extend(metadata.out_dir_artifact_digests.iter().map(|artifact| artifact.blake3.clone()));
        }
        mantle_rust_plan_app::UnitExecutionResult {
            observation: mantle_rust_plan_core::UnitObservation {
                effect_id,
                unit_id,
                status: if blocked {
                    mantle_rust_plan_core::UnitObservationStatus::Failed
                } else {
                    mantle_rust_plan_core::UnitObservationStatus::Succeeded
                },
                exit_code: if blocked { None } else { Some(0) },
                diagnostics_code: self
                    .blocker
                    .as_ref()
                    .map(|blocker| blocker.class.clone())
                    .or_else(|| receipt.map(|receipt| receipt.rebuild_reason.clone())),
            },
            cache,
            process_attempts,
            restored_compiler: None,
            build_script_postprocess_failure: None,
            produced_artifacts,
        }
    }
}

fn restored_compiler_evidence(
    receipt: &RustUnitExecutionReceipt,
    primary: &mantle_rust_plan_core::ResolvedUnitEffect,
    cache: mantle_rust_plan_app::CacheObservation,
) -> Result<mantle_rust_plan_core::RestoredCompilerArtifactObservation, RunError> {
    use mantle_rust_plan_core::Blake3Digest;
    use mantle_rust_plan_core::CompilerRestoreKind;
    let cache_kind = match cache {
        mantle_rust_plan_app::CacheObservation::ReusedOutput => CompilerRestoreKind::ReusedOutput,
        mantle_rust_plan_app::CacheObservation::RestoredLocal => CompilerRestoreKind::RestoredLocal,
        mantle_rust_plan_app::CacheObservation::RestoredShared => CompilerRestoreKind::RestoredShared,
        _ => return Err(RunError::Internal("build-script compiler restoration has no cache hit".to_string())),
    };
    let output_artifact_set_identity =
        mantle_rust_plan_core::hash_legacy_receipt_preimage(&receipt.output_artifact_digests)
            .map_err(|error| RunError::Internal(error.to_string()))
            .and_then(|identity| {
                Blake3Digest::parse(identity).map_err(|error| RunError::Internal(error.to_string()))
            })?;
    let cache_receipt_identity = Blake3Digest::parse(receipt.receipt_hash.clone())
        .map_err(|error| RunError::Internal(format!("cached Rust unit receipt identity: {error}")))?;
    let output_artifact_count = u32::try_from(receipt.output_artifact_digests.len())
        .map_err(|_| RunError::Internal("restored Rust output artifact count exceeds its bound".to_string()))?;
    Ok(mantle_rust_plan_core::RestoredCompilerArtifactObservation {
        effect_id: primary.facts.effect_id.clone(),
        unit_id: primary.facts.unit_id.clone(),
        compiler_resolved_blake3: primary.resolved_blake3.clone(),
        cache_receipt_identity,
        declared_outputs: receipt.declared_outputs.clone(),
        output_artifact_set_identity,
        output_artifact_count,
        cache_kind,
    })
}

impl<D: SelectedUnitExecutionDelegate> mantle_rust_plan_app::UnitExecutor for SelectedRustUnitExecutor<'_, D> {
    type Prepared = NativePreparedTopologyUnit;
    type Receipt = RustUnitExecutionReceipt;

    fn prepare_unit(
        &mut self,
        effect: &mantle_rust_plan_core::ExistingUnitEffect,
    ) -> Result<mantle_rust_plan_app::PrepareOutcome<Self::Prepared>, mantle_rust_plan_app::AdapterError> {
        let index = self.effect_index_by_id.get(&effect.unit_id.0).copied().ok_or_else(|| {
            mantle_rust_plan_app::AdapterError::new("missing-unit-effect", "planned Rust unit has no derivation")
        })?;
        let selected = self.delegate.expected_unit(index).ok_or_else(|| {
            mantle_rust_plan_app::AdapterError::new("missing-unit-effect", "planned Rust unit has no derivation")
        })?;
        if effect.arguments != selected.derivation.args
            || effect.environment.iter().map(|(key, value)| (key.as_str(), value.as_str())).ne(selected
                .derivation
                .env
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())))
            || effect.expected_outputs != selected.derivation.outputs
            || effect.input_identities != selected.derivation.inputs
        {
            return Err(mantle_rust_plan_app::AdapterError::new(
                "unit-effect-drift",
                "planned Rust unit effect does not match the selected derivation",
            ));
        }
        if !self.delegate.is_unit_supported(selected, index) {
            return Err(mantle_rust_plan_app::AdapterError::new(
                "unsupported-unit-effect",
                "selected Rust derivation has no supported execution handler",
            ));
        }
        let selected_cloned = selected.clone();
        let bound = match self.delegate.bind_unit(index, &selected_cloned) {
            Ok(Ok(bound)) => bound,
            Ok(Err(blocker)) => {
                self.blocker = Some(blocker);
                return Ok(mantle_rust_plan_app::PrepareOutcome::Stopped(self.completed_observation(
                    effect.effect_id.clone(),
                    effect.unit_id.clone(),
                    None,
                    mantle_rust_plan_app::CacheObservation::NotObserved,
                    Vec::new(),
                )));
            }
            Err(error) => return Err(self.capability_error(error)),
        };
        let inputs = match prepare_rust_unit_for_cache(&bound, self.options) {
            Ok(Ok(inputs)) => inputs,
            Ok(Err(receipt)) => {
                self.blocker = self.delegate.failure_blocker(index, &selected_cloned, &receipt);
                self.delegate.push_execution(receipt);
                return Ok(mantle_rust_plan_app::PrepareOutcome::Stopped(self.completed_observation(
                    effect.effect_id.clone(),
                    effect.unit_id.clone(),
                    self.delegate.executions().last(),
                    mantle_rust_plan_app::CacheObservation::NotObserved,
                    Vec::new(),
                )));
            }
            Err(error) => return Err(self.capability_error(error)),
        };
        let facts = topology_primary_process_facts(
            effect,
            &bound,
            &inputs,
            self.options,
            self.delegate.executions(),
            self.delegate.metadata_runs(),
        )?;
        Ok(mantle_rust_plan_app::PrepareOutcome::Ready {
            prepared: NativePreparedTopologyUnit {
                unit_index: index,
                unit: bound,
                inputs: Some(inputs),
                effect_id: effect.effect_id.clone(),
                unit_id: effect.unit_id.clone(),
                process_attempts: Vec::new(),
                restored_compiler: None,
            },
            facts,
        })
    }

    fn execute_miss(
        &mut self,
        prepared: &mut Self::Prepared,
        planned: &mantle_rust_plan_core::ExistingUnitEffect,
        effect: mantle_rust_plan_core::ResolvedUnitEffect,
    ) -> Result<Self::Receipt, mantle_rust_plan_app::AdapterError> {
        let inputs = prepared.inputs.take().expect("prepared Rust unit has cache inputs");
        let (receipt, attempts) =
            match execute_uncached_rust_unit(&prepared.unit, self.options, inputs, planned, effect) {
                Ok(result) => result,
                Err(error) => return Err(self.capability_error(error)),
            };
        prepared.process_attempts.extend(attempts);
        Ok(receipt)
    }

    fn finish_unit(
        &mut self,
        planned: &mantle_rust_plan_core::ExistingUnitEffect,
        mut prepared: Self::Prepared,
        receipt: Self::Receipt,
        cache: mantle_rust_plan_app::CacheObservation,
        primary: Option<&mantle_rust_plan_core::ResolvedUnitEffect>,
    ) -> Result<mantle_rust_plan_app::UnitExecutionResult, mantle_rust_plan_app::AdapterError> {
        let index = prepared.unit_index;
        let selected = self
            .delegate
            .expected_unit(index)
            .ok_or_else(|| {
                mantle_rust_plan_app::AdapterError::new("missing-unit-effect", "planned Rust unit has no derivation")
            })?
            .clone();
        self.blocker = self.delegate.failure_blocker(index, &selected, &receipt);
        self.delegate.push_execution(receipt);
        let mut postprocess_failure = None;
        if self.blocker.is_none() {
            let outcome = self.delegate.record_success_outputs(SelectedUnitSuccessContext {
                index,
                selected: &selected,
                bound: &prepared.unit,
                planned,
                options: self.options,
                cache,
                primary,
                restored_compiler: prepared.restored_compiler.as_ref(),
                process_attempts: &mut prepared.process_attempts,
                postprocess_failure: &mut postprocess_failure,
            });
            match outcome {
                Ok(blocker) if blocker.is_some() => self.blocker = blocker,
                Ok(_) => {}
                Err(error) => return Err(self.capability_error(error)),
            }
        }
        let mut result = self.completed_observation(
            prepared.effect_id,
            prepared.unit_id,
            self.delegate.executions().last(),
            cache,
            prepared.process_attempts,
        );
        result.restored_compiler = prepared.restored_compiler;
        result.build_script_postprocess_failure = postprocess_failure;
        Ok(result)
    }
}

impl<D: SelectedUnitExecutionDelegate>
    mantle_rust_plan_app::RustCacheAccess<NativePreparedTopologyUnit, RustUnitExecutionReceipt>
    for SelectedRustUnitExecutor<'_, D>
{
    fn restore_or_miss(
        &mut self,
        prepared: &mut NativePreparedTopologyUnit,
        effect: &mantle_rust_plan_core::ResolvedUnitEffect,
    ) -> Result<mantle_rust_plan_app::CacheRestore<RustUnitExecutionReceipt>, mantle_rust_plan_app::AdapterError> {
        request_native_wait_attempt(self.options, effect, &prepared.unit);
        let result = restore_or_miss_rust_unit(
            &prepared.unit,
            self.options,
            prepared.inputs.as_mut().expect("prepared Rust unit has cache inputs"),
        );
        match result {
            Ok(Some((receipt, cache))) => {
                record_native_wait_cache(self.options, effect, &prepared.unit, &receipt);
                if prepared.unit.target_kind == "custom-build"
                    && matches!(
                        cache,
                        mantle_rust_plan_app::CacheObservation::ReusedOutput
                            | mantle_rust_plan_app::CacheObservation::RestoredLocal
                            | mantle_rust_plan_app::CacheObservation::RestoredShared
                    )
                {
                    let evidence = match restored_compiler_evidence(&receipt, effect, cache) {
                        Ok(evidence) => evidence,
                        Err(error) => return Err(self.capability_error(error)),
                    };
                    prepared.restored_compiler = Some(evidence);
                }
                Ok(mantle_rust_plan_app::CacheRestore::Terminal { receipt, cache })
            }
            Ok(None) => Ok(mantle_rust_plan_app::CacheRestore::Miss),
            Err(error) => Err(self.capability_error(error)),
        }
    }
}

struct SelectedUnitsAppOutcome {
    execution_outcome: mantle_rust_plan_core::PlanExecutionOutcome,
    blocker: Option<RustUnitExecutionBlocker>,
}

fn execute_selected_units_via_app<D: SelectedUnitExecutionDelegate>(
    effects: &[mantle_rust_plan_core::ExistingUnitEffect],
    options: &RustUnitExecutionOptions,
    delegate: &mut D,
) -> Result<SelectedUnitsAppOutcome, RunError> {
    let effect_index_by_id =
        effects.iter().enumerate().map(|(index, effect)| (effect.unit_id.0.clone(), index)).collect();
    let mut executor = SelectedRustUnitExecutor {
        options,
        effect_index_by_id,
        delegate,
        blocker: None,
        error: None,
    };
    match mantle_rust_plan_app::execute_existing_units(effects, &mut executor) {
        Ok(observed) => Ok(SelectedUnitsAppOutcome {
            execution_outcome: observed.execution,
            blocker: executor.blocker,
        }),
        Err(mantle_rust_plan_app::ExecutionError::Adapter(error)) => {
            if let Some(source) = executor.error {
                return Err(source);
            }
            Err(RunError::Internal(format!("Rust plan adapter {}: {}", error.code, error.detail)))
        }
        Err(mantle_rust_plan_app::ExecutionError::Blocked(blockers)) => {
            let blocker = blockers.first().ok_or_else(|| {
                RunError::Internal("Rust plan adapter rejected unit effects without a blocker".to_string())
            })?;
            Ok(SelectedUnitsAppOutcome {
                execution_outcome: mantle_rust_plan_core::PlanExecutionOutcome::Failed { failed_effect_count: 1 },
                blocker: Some(RustUnitExecutionBlocker {
                    class: blocker.code.clone(),
                    message: blocker.message.clone(),
                }),
            })
        }
    }
}

struct TopologyUnitDelegate<'a> {
    graph: &'a UnitDerivationGraphSummary,
    ordered_indices: &'a [usize],
    state: RustUnitTopologyExecutionState,
}

impl SelectedUnitExecutionDelegate for TopologyUnitDelegate<'_> {
    fn expected_unit(&self, index: usize) -> Option<&RustUnitDerivationSummary> {
        self.ordered_indices.get(index).and_then(|unit_index| self.graph.derivations.get(*unit_index))
    }

    fn is_unit_supported(&self, unit: &RustUnitDerivationSummary, _index: usize) -> bool {
        is_supported_host_dependency_unit(unit) || is_supported_host_unit(unit) || is_supported_target_unit(unit)
    }

    fn bind_unit(
        &mut self,
        _index: usize,
        selected: &RustUnitDerivationSummary,
    ) -> Result<Result<RustUnitDerivationSummary, RustUnitExecutionBlocker>, RunError> {
        Ok(bind_selected_topology_derivation(self.graph, selected, &self.state))
    }

    fn failure_blocker(
        &self,
        _index: usize,
        selected: &RustUnitDerivationSummary,
        receipt: &RustUnitExecutionReceipt,
    ) -> Option<RustUnitExecutionBlocker> {
        topology_unit_failed_blocker(
            receipt,
            "topology-unit-failed",
            format!("unit {} did not execute successfully", selected.unit_id),
        )
    }

    fn record_success_outputs(
        &mut self,
        ctx: SelectedUnitSuccessContext<'_>,
    ) -> Result<Option<RustUnitExecutionBlocker>, RunError> {
        let mut inputs = TopologyUnitExecutionInputs {
            options: ctx.options,
            unit: ctx.selected,
            state: &mut self.state,
        };
        if is_supported_host_dependency_unit(ctx.selected) {
            if ctx.selected.target_kind == "lib" {
                match produced_library_artifact_path(ctx.bound, ctx.options)? {
                    Ok(path) => inputs.state.host_dependency_artifacts.record_unit(ctx.selected, path),
                    Err(blocker) => return Ok(Some(blocker)),
                }
            }
            return Ok(None);
        }
        if is_supported_host_unit(ctx.selected) {
            let observed_compiler = ctx.process_attempts.last();
            let compiler_effect = ctx.primary.or_else(|| observed_compiler.map(|attempt| &attempt.effect));
            let admission = compiler_effect.map(|compiler| BuildScriptAdmissionContext {
                planned: ctx.planned,
                primary: compiler,
                observed_compiler: observed_compiler.map(|attempt| &attempt.observation),
                restored_compiler: ctx.restored_compiler,
            });
            let mut script_attempts = Vec::new();
            let outcome = match produced_host_artifact_path(ctx.selected, ctx.options)? {
                Ok(path) => record_host_topology_outputs(
                    &mut inputs,
                    ctx.bound,
                    path,
                    admission.as_ref(),
                    &mut script_attempts,
                    ctx.cache,
                    ctx.postprocess_failure,
                )?,
                Err(blocker) => Some(blocker),
            };
            ctx.process_attempts.extend(script_attempts);
            return Ok(outcome);
        }
        if ctx.selected.target_kind == "lib" {
            match produced_library_artifact_path(ctx.bound, ctx.options)? {
                Ok(path) => inputs.state.target_artifacts.record_unit(ctx.selected, path),
                Err(blocker) => return Ok(Some(blocker)),
            }
        }
        Ok(None)
    }

    fn executions(&self) -> &[RustUnitExecutionReceipt] {
        &self.state.executions
    }

    fn push_execution(&mut self, receipt: RustUnitExecutionReceipt) {
        self.state.executions.push(receipt);
    }

    fn metadata_runs(&self) -> &[BuildScriptMetadataRunReceipt] {
        &self.state.metadata_runs
    }

    fn last_metadata_run(&self) -> Option<&BuildScriptMetadataRunReceipt> {
        self.state.metadata_runs.last()
    }
}

pub(crate) fn execute_rust_unit_topology(
    native_registry_sources: &NativeRegistrySourcePlanningSummary,
    native_host_graph: &NativeHostUnitGraphPlanningSummary,
    graph: &UnitDerivationGraphSummary,
    options: &RustUnitExecutionOptions,
) -> Result<RustUnitTopologyExecutionReceipt, RunError> {
    debug_assert!(!options.rustc.as_os_str().is_empty());
    debug_assert!(!options.output_root.as_os_str().is_empty());
    if let Some(blocker) = validate_native_registry_topology_inputs(native_registry_sources, graph) {
        return topology_receipt("blocked", Vec::new(), Vec::new(), Some(blocker));
    }
    if let Some(blocker) = validate_native_host_artifact_topology_inputs(native_host_graph, graph, "topology") {
        return topology_receipt("blocked", Vec::new(), Vec::new(), Some(blocker));
    }
    if !graph.ready {
        return topology_receipt(
            "blocked",
            Vec::new(),
            Vec::new(),
            Some(RustUnitExecutionBlocker {
                class: "unit-derivation-graph-blocked".to_string(),
                message: "unit_derivation_graph is not ready; resolve planning blockers before topology execution"
                    .to_string(),
            }),
        );
    }
    if let Some(blocker) = validate_role_sensitive_artifact_graph(graph, &host_target_triple()) {
        return topology_receipt("blocked", Vec::new(), Vec::new(), Some(blocker));
    }
    let topology = match combined_unit_topology(graph) {
        Ok(topology) => topology,
        Err(blocker) => return topology_receipt("blocked", Vec::new(), Vec::new(), Some(blocker)),
    };
    if topology.ordered_indices.is_empty() {
        return topology_receipt("success", Vec::new(), Vec::new(), None);
    }
    let facts = match existing_topology_unit_facts(graph, &topology) {
        Ok(facts) => facts,
        Err(blocker) => return topology_receipt("blocked", Vec::new(), Vec::new(), Some(blocker)),
    };
    let effects = match mantle_rust_plan_app::plan_existing_unit_effects(facts) {
        Ok(effects) => effects,
        Err(blockers) => {
            let blocker = &blockers[0];
            return topology_receipt(
                "blocked",
                Vec::new(),
                Vec::new(),
                Some(RustUnitExecutionBlocker {
                    class: blocker.code.clone(),
                    message: blocker.message.clone(),
                }),
            );
        }
    };
    let mut delegate = TopologyUnitDelegate {
        graph,
        ordered_indices: &topology.ordered_indices,
        state: RustUnitTopologyExecutionState::default(),
    };
    delegate.state.executions.reserve(effects.len());
    let outcome = execute_selected_units_via_app(&effects, options, &mut delegate)?;
    // The application stops on the first failed observation; the shell keeps
    // the original blocker, cache reports and ordered execution receipts.
    if let Some(blocker) = outcome.blocker {
        return topology_receipt("blocked", delegate.state.executions, delegate.state.metadata_runs, Some(blocker));
    }
    if outcome.execution_outcome != mantle_rust_plan_core::PlanExecutionOutcome::Completed {
        return Err(RunError::Internal("Rust plan adapter rejected observed unit execution".to_string()));
    }
    topology_receipt("success", delegate.state.executions, delegate.state.metadata_runs, None)
}

struct DevDependencyTestPlan<'a> {
    package: &'a NativePackagePlanningSummary,
    test_name: String,
    test_source: PathBuf,
}

struct DevDependencyTestPlanFailure {
    package_id: Option<String>,
    test_name: Option<String>,
    dependency_names: Vec<String>,
    blocker: RustUnitExecutionBlocker,
}

fn dev_dependency_names(package: &NativePackagePlanningSummary) -> Vec<String> {
    package.dev_dependencies.iter().map(|dependency| dependency.name.clone()).collect()
}

fn dev_dependency_test_package(
    planning: &NativePackageTargetPlanningSummary,
) -> Result<&NativePackagePlanningSummary, DevDependencyTestPlanFailure> {
    let candidate_packages =
        planning.packages.iter().filter(|package| !package.dev_dependencies.is_empty()).collect::<Vec<_>>();
    if candidate_packages.len() != UNIQUE_CANDIDATE_COUNT {
        return Err(DevDependencyTestPlanFailure {
            package_id: None,
            test_name: None,
            dependency_names: Vec::new(),
            blocker: RustUnitExecutionBlocker {
                class: "ambiguous-dev-dependency-test-topology".to_string(),
                message: format!(
                    "expected exactly one package with dev-dependencies for bounded execution, found {}",
                    candidate_packages.len()
                ),
            },
        });
    }
    Ok(candidate_packages[0])
}

fn native_dev_dependency_test_plan(
    planning: &NativePackageTargetPlanningSummary,
) -> Result<DevDependencyTestPlan<'_>, DevDependencyTestPlanFailure> {
    debug_assert!(planning.ready);
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    let package = dev_dependency_test_package(planning)?;
    let dependency_names = dev_dependency_names(package);
    let manifest_path = Path::new(&package.manifest_path);
    let source_root = manifest_path.parent().ok_or_else(|| DevDependencyTestPlanFailure {
        package_id: Some(package.package_id.clone()),
        test_name: None,
        dependency_names: dependency_names.clone(),
        blocker: RustUnitExecutionBlocker {
            class: "invalid-test-manifest-path".to_string(),
            message: format!("package manifest path has no parent: {}", package.manifest_path),
        },
    })?;
    let manifest = read_native_manifest(manifest_path).map_err(|message| DevDependencyTestPlanFailure {
        package_id: Some(package.package_id.clone()),
        test_name: None,
        dependency_names: dependency_names.clone(),
        blocker: RustUnitExecutionBlocker {
            class: "unreadable-test-manifest".to_string(),
            message,
        },
    })?;
    let eligible_tests = manifest.test.iter().filter(|test| !test.harness).collect::<Vec<_>>();
    if eligible_tests.len() != UNIQUE_CANDIDATE_COUNT {
        return Err(DevDependencyTestPlanFailure {
            package_id: Some(package.package_id.clone()),
            test_name: None,
            dependency_names,
            blocker: RustUnitExecutionBlocker {
                class: "unsupported-cargo-test-harness".to_string(),
                message: "bounded dev-dependency test execution requires exactly one explicit [[test]] target with harness = false".to_string(),
            },
        });
    }
    let test = eligible_tests[0];
    let test_name = test.name.clone().unwrap_or_else(|| "dev_dependency_test".to_string());
    let default_test_path = format!("tests/{test_name}.rs");
    let test_source = source_root.join(test.path.as_deref().unwrap_or(&default_test_path));
    if !test_source.is_file() {
        return Err(DevDependencyTestPlanFailure {
            package_id: Some(package.package_id.clone()),
            test_name: Some(test_name),
            dependency_names,
            blocker: RustUnitExecutionBlocker {
                class: "missing-test-unit-derivation".to_string(),
                message: format!("declared test target source is not readable: {}", test_source.display()),
            },
        });
    }
    Ok(DevDependencyTestPlan {
        package,
        test_name,
        test_source,
    })
}

#[derive(Default)]
struct DevDependencyExecutionState {
    executions: Vec<RustUnitExecutionReceipt>,
    produced_artifacts: BTreeMap<String, PathBuf>,
    dependency_artifacts: Vec<RustDependencyArtifact>,
    package_ids: Vec<String>,
    blocker: Option<RustUnitExecutionBlocker>,
}
struct SelectedDevDependencyProducer<'a> {
    unit: RustUnitDerivationSummary,
    dependency: &'a NativePathDependencySummary,
}

fn dev_dependency_producer_artifact(
    producer: &RustUnitDerivationSummary,
    dependency: &NativePathDependencySummary,
) -> RustDependencyArtifact {
    RustDependencyArtifact {
        package_id: producer.package_id.clone(),
        name: dependency.name.clone(),
        producer_unit_id: Some(producer.unit_id.clone()),
        artifact: format!("artifact:{}:{}", producer.package_id, dependency.name),
    }
}

fn select_dev_dependency_producers<'a>(
    plan: &'a DevDependencyTestPlan<'_>,
    planning: &NativePackageTargetPlanningSummary,
    graph: &UnitDerivationGraphSummary,
) -> Result<Vec<SelectedDevDependencyProducer<'a>>, RustUnitExecutionBlocker> {
    let packages_by_manifest = planning
        .packages
        .iter()
        .map(|candidate| (normalize_path_string(Path::new(&candidate.manifest_path)), candidate))
        .collect::<BTreeMap<_, _>>();
    let mut selected = Vec::with_capacity(plan.package.dev_dependencies.len());
    for dependency in &plan.package.dev_dependencies {
        let package = packages_by_manifest
            .get(&normalize_path_string(Path::new(&dependency.manifest_path)))
            .ok_or_else(|| RustUnitExecutionBlocker {
                class: "missing-dev-dependency-source".to_string(),
                message: format!("dev dependency `{}` has no native package source facts", dependency.name),
            })?;
        let unit = match graph
            .derivations
            .iter()
            .find(|unit| unit.package_id == package.package_id && unit.target_kind == "lib" && unit.mode == "build")
        {
            Some(unit) => unit.clone(),
            None => dev_dependency_lib_derivation(package, &dependency.name)?,
        };
        selected.push(SelectedDevDependencyProducer { unit, dependency });
    }
    Ok(selected)
}

struct DevDependencyTestDelegate<'a> {
    graph: &'a UnitDerivationGraphSummary,
    plan: &'a DevDependencyTestPlan<'a>,
    selected_producers: &'a [SelectedDevDependencyProducer<'a>],
    test_derivation: &'a RustUnitDerivationSummary,
    state: DevDependencyExecutionState,
}

impl SelectedUnitExecutionDelegate for DevDependencyTestDelegate<'_> {
    fn expected_unit(&self, index: usize) -> Option<&RustUnitDerivationSummary> {
        if index < self.selected_producers.len() {
            Some(&self.selected_producers[index].unit)
        } else if index == self.selected_producers.len() {
            Some(self.test_derivation)
        } else {
            None
        }
    }

    fn is_unit_supported(&self, unit: &RustUnitDerivationSummary, index: usize) -> bool {
        if index < self.selected_producers.len() {
            is_supported_target_unit(unit)
        } else {
            unit.execution_kind == TARGET_EXECUTION_KIND && unit.target_kind == "test"
        }
    }

    fn bind_unit(
        &mut self,
        index: usize,
        selected: &RustUnitDerivationSummary,
    ) -> Result<Result<RustUnitDerivationSummary, RustUnitExecutionBlocker>, RunError> {
        if index < self.selected_producers.len() {
            return bind_all_dependency_artifacts(selected, &self.state.produced_artifacts).map(Ok);
        }
        self.state.dependency_artifacts.sort();
        self.state.dependency_artifacts.dedup();
        let mut test_unit = dev_dependency_test_unit(self.plan, &self.state);
        test_unit = bind_all_dependency_artifacts(&test_unit, &self.state.produced_artifacts)?;
        test_unit.rustc_args_digest_blake3 =
            blake3::hash(test_unit.derivation.args.join("\0").as_bytes()).to_hex().to_string();
        Ok(Ok(test_unit))
    }

    fn failure_blocker(
        &self,
        index: usize,
        selected: &RustUnitDerivationSummary,
        receipt: &RustUnitExecutionReceipt,
    ) -> Option<RustUnitExecutionBlocker> {
        if index < self.selected_producers.len() {
            topology_unit_failed_blocker(
                receipt,
                "dev-dependency-producer-failed",
                format!("dev dependency producer {} did not execute successfully", selected.unit_id),
            )
        } else {
            topology_unit_failed_blocker(
                receipt,
                "dev-dependency-test-unit-failed",
                format!("dev-dependency test unit {} did not execute successfully", selected.unit_id),
            )
        }
    }

    fn record_success_outputs(
        &mut self,
        ctx: SelectedUnitSuccessContext<'_>,
    ) -> Result<Option<RustUnitExecutionBlocker>, RunError> {
        if ctx.index >= self.selected_producers.len() {
            return Ok(None);
        }
        let dependency = self.selected_producers[ctx.index].dependency;
        let path = match produced_library_artifact_path(ctx.bound, ctx.options)? {
            Ok(path) => path,
            Err(blocker) => return Ok(Some(blocker)),
        };
        insert_btree_entry_with_bound(
            &mut self.state.produced_artifacts,
            ctx.selected.package_id.clone(),
            path,
            self.graph.derivations.len(),
        );
        self.state.dependency_artifacts.push(dev_dependency_producer_artifact(ctx.selected, dependency));
        self.state.package_ids.push(ctx.selected.package_id.clone());
        Ok(None)
    }

    fn executions(&self) -> &[RustUnitExecutionReceipt] {
        &self.state.executions
    }

    fn push_execution(&mut self, receipt: RustUnitExecutionReceipt) {
        self.state.executions.push(receipt);
    }

    fn metadata_runs(&self) -> &[BuildScriptMetadataRunReceipt] {
        &[]
    }

    fn last_metadata_run(&self) -> Option<&BuildScriptMetadataRunReceipt> {
        None
    }
}

fn dev_dependency_test_rustc_args(
    plan: &DevDependencyTestPlan<'_>,
    dependency_artifacts: &[RustDependencyArtifact],
) -> (Vec<String>, String) {
    debug_assert!(!plan.test_name.is_empty());
    debug_assert!(plan.test_source.is_file());
    let mut args = vec![
        "--crate-name".to_string(),
        rust_crate_name(&plan.test_name),
        "--edition".to_string(),
        native_package_test_edition(plan.package),
        normalize_path_string(&plan.test_source),
        "--emit=link".to_string(),
        "--crate-type".to_string(),
        "bin".to_string(),
    ];
    append_profile_codegen_args(&mut args, CARGO_PROFILE_TEST, false, false);
    if let Some(linker) = resolve_tool_path("cc") {
        args.push(RUSTC_CODEGEN_OPTION_FLAG.to_string());
        args.push(format!("linker={}", normalize_path_string(&linker)));
    }
    let crate_types = ["bin".to_string()];
    let rustc_metadata_hash = rustc_unit_metadata_disambiguator(RustcMetadataDisambiguatorInputs {
        package_id: &plan.package.package_id,
        target_name: &plan.test_name,
        target_kind: "test",
        mode: "test",
        profile: CARGO_PROFILE_TEST,
        source_digest: &plan.package.source_digest,
        selected_features: &[],
        crate_types: &crate_types,
    });
    append_rustc_metadata_args(&mut args, &rustc_metadata_hash);
    for dependency in dependency_artifacts {
        args.push(RUSTC_EXTERN_FLAG.to_string());
        args.push(format!("{}={}", dependency.name, dependency.artifact));
    }
    (args, rustc_metadata_hash)
}

fn dev_dependency_test_unit(
    plan: &DevDependencyTestPlan<'_>,
    state: &DevDependencyExecutionState,
) -> RustUnitDerivationSummary {
    debug_assert!(!plan.test_name.is_empty());
    debug_assert!(!state.dependency_artifacts.is_empty());
    let (args, rustc_metadata_hash) = dev_dependency_test_rustc_args(plan, &state.dependency_artifacts);
    let unit_id = format!("native-dev-dependency-test:{}:{}", plan.package.package_id, plan.test_name);
    let env = BTreeMap::from([
        ("CRATE_KIND".to_string(), "test".to_string()),
        ("MODE".to_string(), "test".to_string()),
        ("PACKAGE_ID".to_string(), plan.package.package_id.clone()),
        ("PROFILE".to_string(), CARGO_PROFILE_TEST.to_string()),
    ]);
    RustUnitDerivationSummary {
        unit_id,
        package_id: plan.package.package_id.clone(),
        target_name: plan.test_name.clone(),
        target_kind: "test".to_string(),
        execution_kind: TARGET_EXECUTION_KIND.to_string(),
        selected_triple: host_target_triple(),
        rustc_metadata_hash,
        crate_types: vec!["bin".to_string()],
        mode: "test".to_string(),
        profile: CARGO_PROFILE_TEST.to_string(),
        source_digest: plan.package.source_digest.clone(),
        dependency_artifacts: state.dependency_artifacts.clone(),
        consumed_host_artifacts: Vec::new(),
        metadata_dependencies: Vec::new(),
        generated_metadata: None,
        derivation: ReviewableRustDerivation {
            name: derivation_name(&plan.test_name, 0),
            builder: "rustc".to_string(),
            system: "x86_64-linux".to_string(),
            args,
            outputs: vec!["out".to_string()],
            env,
            inputs: native_derivation_inputs(
                &plan.package.package_id,
                &plan.package.source_digest,
                &state.dependency_artifacts,
                &[],
            ),
            addressing_mode: "content-addressed".to_string(),
        },
        rustc_args_digest_blake3: String::new(),
    }
}

fn validate_dev_dependency_topology_inputs(
    planning: &NativePackageTargetPlanningSummary,
    graph: &UnitDerivationGraphSummary,
) -> Result<Option<RustDevDependencyTestTopologyExecutionReceipt>, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(planning.packages.iter().all(|pkg| !pkg.package_id.is_empty()));
    debug_assert_eq!(graph.derivation_count, graph.derivations.len());
    if !planning.ready {
        return dev_dependency_test_topology_receipt(DevDependencyTopologyReceiptInputs {
            execution_status: "blocked",
            package_id: None,
            test_target: None,
            dev_dependency_packages: Vec::new(),
            unit_executions: Vec::new(),
            blocker: Some(RustUnitExecutionBlocker {
                class: "dev-dependency-test-planning-not-ready".to_string(),
                message: "native_rust_dev_dependency_test_topology_execution requires ready native package/dev-dependency planning evidence".to_string(),
            }),
        })
        .map(Some);
    }
    if !graph.ready {
        return dev_dependency_test_topology_receipt(DevDependencyTopologyReceiptInputs {
            execution_status: "blocked",
            package_id: None,
            test_target: None,
            dev_dependency_packages: Vec::new(),
            unit_executions: Vec::new(),
            blocker: Some(RustUnitExecutionBlocker {
                class: "unit-derivation-graph-blocked".to_string(),
                message: "unit_derivation_graph is not ready; resolve planning blockers before dev-dependency test topology execution".to_string(),
            }),
        })
        .map(Some);
    }
    Ok(None)
}

pub(crate) fn execute_native_rust_dev_dependency_test_topology(
    native_package_target_planning: &NativePackageTargetPlanningSummary,
    graph: &UnitDerivationGraphSummary,
    options: &RustUnitExecutionOptions,
) -> Result<RustDevDependencyTestTopologyExecutionReceipt, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!options.rustc.as_os_str().is_empty());
    debug_assert!(!options.output_root.as_os_str().is_empty());
    if let Some(receipt) = validate_dev_dependency_topology_inputs(native_package_target_planning, graph)? {
        return Ok(receipt);
    }
    let plan = match native_dev_dependency_test_plan(native_package_target_planning) {
        Ok(plan) => plan,
        Err(failure) if failure.blocker.class == "invalid-test-manifest-path" => {
            return Err(RunError::Internal(failure.blocker.message));
        }
        Err(failure) => {
            return dev_dependency_test_topology_receipt(DevDependencyTopologyReceiptInputs {
                execution_status: "blocked",
                package_id: failure.package_id,
                test_target: failure.test_name,
                dev_dependency_packages: failure.dependency_names,
                unit_executions: Vec::new(),
                blocker: Some(failure.blocker),
            });
        }
    };
    let selected_producers = match select_dev_dependency_producers(&plan, native_package_target_planning, graph) {
        Ok(selected) => selected,
        Err(blocker) => {
            return dev_dependency_test_topology_receipt(DevDependencyTopologyReceiptInputs {
                execution_status: "blocked",
                package_id: Some(plan.package.package_id.clone()),
                test_target: Some(plan.test_name.clone()),
                dev_dependency_packages: Vec::new(),
                unit_executions: Vec::new(),
                blocker: Some(blocker),
            });
        }
    };
    let mut draft = DevDependencyExecutionState {
        dependency_artifacts: selected_producers
            .iter()
            .map(|producer| dev_dependency_producer_artifact(&producer.unit, producer.dependency))
            .collect(),
        ..DevDependencyExecutionState::default()
    };
    draft.dependency_artifacts.sort();
    draft.dependency_artifacts.dedup();
    let test_derivation = dev_dependency_test_unit(&plan, &draft);
    let mut selected = selected_producers.iter().map(|producer| &producer.unit).collect::<Vec<_>>();
    selected.push(&test_derivation);
    let effects = match plan_selected_rust_unit_effects(&selected) {
        Ok(effects) => effects,
        Err(blocker) => {
            return dev_dependency_test_topology_receipt(DevDependencyTopologyReceiptInputs {
                execution_status: "blocked",
                package_id: Some(plan.package.package_id.clone()),
                test_target: Some(plan.test_name.clone()),
                dev_dependency_packages: Vec::new(),
                unit_executions: Vec::new(),
                blocker: Some(blocker),
            });
        }
    };
    let mut delegate = DevDependencyTestDelegate {
        graph,
        plan: &plan,
        selected_producers: &selected_producers,
        test_derivation: &test_derivation,
        state: DevDependencyExecutionState::default(),
    };
    delegate.state.executions.reserve(effects.len());
    let outcome = execute_selected_units_via_app(&effects, options, &mut delegate)?;
    delegate.state.package_ids.sort();
    delegate.state.package_ids.dedup();
    let status = if outcome.blocker.is_some() {
        "blocked"
    } else {
        "success"
    };
    dev_dependency_test_topology_receipt(DevDependencyTopologyReceiptInputs {
        execution_status: status,
        package_id: Some(plan.package.package_id.clone()),
        test_target: Some(plan.test_name.clone()),
        dev_dependency_packages: delegate.state.package_ids,
        unit_executions: delegate.state.executions,
        blocker: outcome.blocker,
    })
}

struct WorkspaceDependencyPlan<'a> {
    package: &'a NativePackagePlanningSummary,
    dependencies: Vec<&'a NativeWorkspaceDependencySummary>,
    workspace_root: Option<String>,
}

fn workspace_dependency_plan(
    planning: &NativePackageTargetPlanningSummary,
) -> Result<WorkspaceDependencyPlan<'_>, RustUnitExecutionBlocker> {
    debug_assert!(planning.ready);
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    let candidate_packages = planning
        .packages
        .iter()
        .filter(|package| package.workspace_dependencies.iter().any(|dependency| dependency.decision == "selected"))
        .collect::<Vec<_>>();
    if candidate_packages.len() != UNIQUE_CANDIDATE_COUNT {
        return Err(RustUnitExecutionBlocker {
            class: "ambiguous-workspace-dependency-topology".to_string(),
            message: format!(
                "expected exactly one package with selected workspace-inherited dependencies for bounded execution, found {}",
                candidate_packages.len()
            ),
        });
    }
    let package = candidate_packages[0];
    let dependencies = package
        .workspace_dependencies
        .iter()
        .filter(|dependency| dependency.decision == "selected")
        .collect::<Vec<_>>();
    if dependencies.is_empty() {
        return Err(RustUnitExecutionBlocker {
            class: "missing-workspace-dependency-selection".to_string(),
            message: format!("package {} has no selected workspace-inherited dependency facts", package.package_id),
        });
    }
    Ok(WorkspaceDependencyPlan {
        package,
        workspace_root: package.workspace_dependencies.first().map(|dependency| dependency.workspace_root.clone()),
        dependencies,
    })
}

#[derive(Default)]
struct WorkspaceDependencyExecutionState {
    executions: Vec<RustUnitExecutionReceipt>,
    produced_artifacts: BTreeMap<String, PathBuf>,
    package_ids: Vec<String>,
}
fn select_workspace_dependency_producers<'a>(
    plan: &WorkspaceDependencyPlan<'_>,
    planning: &NativePackageTargetPlanningSummary,
    graph: &'a UnitDerivationGraphSummary,
) -> Result<Vec<&'a RustUnitDerivationSummary>, RustUnitExecutionBlocker> {
    let packages_by_manifest = planning
        .packages
        .iter()
        .map(|candidate| (normalize_path_string(Path::new(&candidate.manifest_path)), candidate))
        .collect::<BTreeMap<_, _>>();
    plan.dependencies
        .iter()
        .map(|dependency| {
            let manifest_path = dependency.manifest_path.as_deref().ok_or_else(|| RustUnitExecutionBlocker {
                class: "missing-workspace-dependency-source".to_string(),
                message: format!("workspace dependency `{}` has no manifest path", dependency.dependency_key),
            })?;
            let package =
                packages_by_manifest.get(&normalize_path_string(Path::new(manifest_path))).ok_or_else(|| {
                    RustUnitExecutionBlocker {
                        class: "missing-workspace-dependency-source".to_string(),
                        message: format!(
                            "workspace dependency `{}` has no native package source facts",
                            dependency.dependency_key
                        ),
                    }
                })?;
            graph
                .derivations
                .iter()
                .find(|unit| unit.package_id == package.package_id && unit.target_kind == "lib" && unit.mode == "build")
                .ok_or_else(|| RustUnitExecutionBlocker {
                    class: "missing-workspace-dependency-artifact".to_string(),
                    message: format!(
                        "workspace dependency `{}` has no supported lib derivation",
                        dependency.dependency_key
                    ),
                })
        })
        .collect()
}

fn select_workspace_dependency_consumer<'a>(
    plan: &WorkspaceDependencyPlan<'_>,
    graph: &'a UnitDerivationGraphSummary,
) -> Result<&'a RustUnitDerivationSummary, RustUnitExecutionBlocker> {
    graph
        .derivations
        .iter()
        .find(|unit| {
            unit.package_id == plan.package.package_id
                && matches!(unit.target_kind.as_str(), "lib" | "bin")
                && unit.mode == "build"
        })
        .ok_or_else(|| RustUnitExecutionBlocker {
            class: "missing-workspace-dependency-consumer".to_string(),
            message: format!(
                "workspace dependency consumer {} has no supported lib/bin derivation",
                plan.package.package_id
            ),
        })
}

struct WorkspaceDependencyDelegate<'a> {
    graph: &'a UnitDerivationGraphSummary,
    producers: &'a [&'a RustUnitDerivationSummary],
    consumer: &'a RustUnitDerivationSummary,
    state: WorkspaceDependencyExecutionState,
}

impl SelectedUnitExecutionDelegate for WorkspaceDependencyDelegate<'_> {
    fn expected_unit(&self, index: usize) -> Option<&RustUnitDerivationSummary> {
        if index < self.producers.len() {
            self.producers.get(index).copied()
        } else if index == self.producers.len() {
            Some(self.consumer)
        } else {
            None
        }
    }

    fn is_unit_supported(&self, unit: &RustUnitDerivationSummary, _index: usize) -> bool {
        is_supported_target_unit(unit)
    }

    fn bind_unit(
        &mut self,
        _index: usize,
        selected: &RustUnitDerivationSummary,
    ) -> Result<Result<RustUnitDerivationSummary, RustUnitExecutionBlocker>, RunError> {
        bind_all_dependency_artifacts(selected, &self.state.produced_artifacts).map(Ok)
    }

    fn failure_blocker(
        &self,
        index: usize,
        selected: &RustUnitDerivationSummary,
        receipt: &RustUnitExecutionReceipt,
    ) -> Option<RustUnitExecutionBlocker> {
        if index < self.producers.len() {
            topology_unit_failed_blocker(
                receipt,
                "workspace-dependency-producer-failed",
                format!("workspace dependency producer {} did not execute successfully", selected.unit_id),
            )
        } else {
            topology_unit_failed_blocker(
                receipt,
                "workspace-dependency-consumer-failed",
                format!("workspace dependency consumer {} did not execute successfully", selected.unit_id),
            )
        }
    }

    fn record_success_outputs(
        &mut self,
        ctx: SelectedUnitSuccessContext<'_>,
    ) -> Result<Option<RustUnitExecutionBlocker>, RunError> {
        if ctx.index >= self.producers.len() {
            return Ok(None);
        }
        let path = match produced_library_artifact_path(ctx.bound, ctx.options)? {
            Ok(path) => path,
            Err(blocker) => return Ok(Some(blocker)),
        };
        insert_btree_entry_with_bound(
            &mut self.state.produced_artifacts,
            ctx.selected.package_id.clone(),
            path,
            self.graph.derivations.len(),
        );
        self.state.package_ids.push(ctx.selected.package_id.clone());
        Ok(None)
    }

    fn executions(&self) -> &[RustUnitExecutionReceipt] {
        &self.state.executions
    }

    fn push_execution(&mut self, receipt: RustUnitExecutionReceipt) {
        self.state.executions.push(receipt);
    }

    fn metadata_runs(&self) -> &[BuildScriptMetadataRunReceipt] {
        &[]
    }

    fn last_metadata_run(&self) -> Option<&BuildScriptMetadataRunReceipt> {
        None
    }
}

fn validate_workspace_dependency_topology_inputs(
    planning: &NativePackageTargetPlanningSummary,
    graph: &UnitDerivationGraphSummary,
) -> Result<Option<RustWorkspaceDependencyTopologyExecutionReceipt>, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(planning.packages.iter().all(|pkg| !pkg.package_id.is_empty()));
    debug_assert_eq!(graph.derivation_count, graph.derivations.len());
    if !planning.ready {
        return workspace_dependency_topology_receipt(WorkspaceDependencyTopologyReceiptInputs {
            execution_status: "blocked",
            workspace_root: None,
            member_package_id: None,
            inherited_dependency_packages: Vec::new(),
            unit_executions: Vec::new(),
            blocker: Some(RustUnitExecutionBlocker {
                class: "workspace-dependency-planning-not-ready".to_string(),
                message: "native_registry_workspace_dependency_topology_execution requires ready native_registry_workspace_dependency_topology_planning evidence".to_string(),
            }),
        })
        .map(Some);
    }
    if !graph.ready {
        return workspace_dependency_topology_receipt(WorkspaceDependencyTopologyReceiptInputs {
            execution_status: "blocked",
            workspace_root: None,
            member_package_id: None,
            inherited_dependency_packages: Vec::new(),
            unit_executions: Vec::new(),
            blocker: Some(RustUnitExecutionBlocker {
                class: "unit-derivation-graph-blocked".to_string(),
                message: "unit_derivation_graph is not ready; resolve planning blockers before workspace-dependency topology execution".to_string(),
            }),
        })
        .map(Some);
    }
    Ok(None)
}

pub(crate) fn execute_native_registry_workspace_dependency_topology(
    native_package_target_planning: &NativePackageTargetPlanningSummary,
    graph: &UnitDerivationGraphSummary,
    options: &RustUnitExecutionOptions,
) -> Result<RustWorkspaceDependencyTopologyExecutionReceipt, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!options.rustc.as_os_str().is_empty());
    debug_assert!(!options.output_root.as_os_str().is_empty());
    if let Some(receipt) = validate_workspace_dependency_topology_inputs(native_package_target_planning, graph)? {
        return Ok(receipt);
    }
    let plan = match workspace_dependency_plan(native_package_target_planning) {
        Ok(plan) => plan,
        Err(blocker) => {
            let package_id = (blocker.class == "missing-workspace-dependency-selection")
                .then(|| {
                    native_package_target_planning
                        .packages
                        .iter()
                        .find(|package| !package.workspace_dependencies.is_empty())
                        .map(|package| package.package_id.clone())
                })
                .flatten();
            return workspace_dependency_topology_receipt(WorkspaceDependencyTopologyReceiptInputs {
                execution_status: "blocked",
                workspace_root: None,
                member_package_id: package_id,
                inherited_dependency_packages: Vec::new(),
                unit_executions: Vec::new(),
                blocker: Some(blocker),
            });
        }
    };
    let preflight =
        select_workspace_dependency_producers(&plan, native_package_target_planning, graph).and_then(|producers| {
            let consumer = select_workspace_dependency_consumer(&plan, graph)?;
            let mut selected = Vec::with_capacity(producers.len() + 1);
            selected.extend(producers.iter().copied());
            selected.push(consumer);
            let effects = plan_selected_rust_unit_effects(&selected)?;
            Ok((producers, consumer, effects))
        });
    let (producers, consumer, effects) = match preflight {
        Ok(selected) => selected,
        Err(blocker) => {
            return workspace_dependency_topology_receipt(WorkspaceDependencyTopologyReceiptInputs {
                execution_status: "blocked",
                workspace_root: plan.workspace_root,
                member_package_id: Some(plan.package.package_id.clone()),
                inherited_dependency_packages: Vec::new(),
                unit_executions: Vec::new(),
                blocker: Some(blocker),
            });
        }
    };
    let mut delegate = WorkspaceDependencyDelegate {
        graph,
        producers: &producers,
        consumer,
        state: WorkspaceDependencyExecutionState::default(),
    };
    delegate.state.executions.reserve(effects.len());
    let outcome = execute_selected_units_via_app(&effects, options, &mut delegate)?;
    delegate.state.package_ids.sort();
    delegate.state.package_ids.dedup();
    let status = if outcome.blocker.is_some() {
        "blocked"
    } else {
        "success"
    };
    workspace_dependency_topology_receipt(WorkspaceDependencyTopologyReceiptInputs {
        execution_status: status,
        workspace_root: plan.workspace_root,
        member_package_id: Some(plan.package.package_id.clone()),
        inherited_dependency_packages: delegate.state.package_ids,
        unit_executions: delegate.state.executions,
        blocker: outcome.blocker,
    })
}

struct PatchSourcePackage<'a> {
    source: &'a NativeRegistrySourceSummary,
    package: &'a NativePackagePlanningSummary,
}

fn patch_source_package<'a>(
    registry_sources: &'a NativeRegistrySourcePlanningSummary,
    package_planning: &'a NativePackageTargetPlanningSummary,
) -> Result<PatchSourcePackage<'a>, RustUnitExecutionBlocker> {
    debug_assert!(registry_sources.ready);
    debug_assert!(package_planning.ready);
    let patch_sources = registry_sources
        .sources
        .iter()
        .filter(|source| source.source_class == "patch-path")
        .collect::<Vec<_>>();
    if patch_sources.len() != UNIQUE_CANDIDATE_COUNT {
        return Err(RustUnitExecutionBlocker {
            class: "ambiguous-patch-source-topology".to_string(),
            message: format!(
                "expected exactly one local patch source for bounded execution, found {}",
                patch_sources.len()
            ),
        });
    }
    let source = patch_sources[0];
    let package = package_planning
        .packages
        .iter()
        .find(|package| manifest_paths_same(&package.manifest_path, Path::new(&source.manifest_path)))
        .ok_or_else(|| RustUnitExecutionBlocker {
            class: "missing-patch-source-package".to_string(),
            message: format!("patch source {} has no native package facts", source.package_id),
        })?;
    Ok(PatchSourcePackage { source, package })
}

struct PatchSourceTopologyPlan<'a> {
    consumer_package: &'a NativePackagePlanningSummary,
    producer: &'a RustUnitDerivationSummary,
    consumer: &'a RustUnitDerivationSummary,
}

fn patch_source_topology_plan<'a>(
    source_package: &PatchSourcePackage<'a>,
    package_planning: &'a NativePackageTargetPlanningSummary,
    graph: &'a UnitDerivationGraphSummary,
) -> Result<PatchSourceTopologyPlan<'a>, RustUnitExecutionBlocker> {
    debug_assert!(!source_package.source.package_id.is_empty());
    debug_assert!(!source_package.package.package_id.is_empty());
    let candidate_consumers = package_planning
        .packages
        .iter()
        .filter(|package| {
            package.package_id != source_package.package.package_id
                && package.path_dependencies.iter().any(|dependency| {
                    manifest_paths_same(&dependency.manifest_path, Path::new(&source_package.source.manifest_path))
                })
        })
        .collect::<Vec<_>>();
    if candidate_consumers.len() != UNIQUE_CANDIDATE_COUNT {
        return Err(RustUnitExecutionBlocker {
            class: "ambiguous-patch-source-consumer".to_string(),
            message: format!(
                "expected exactly one consumer for bounded patch-source execution, found {}",
                candidate_consumers.len()
            ),
        });
    }
    let consumer_package = candidate_consumers[0];
    let producer = graph
        .derivations
        .iter()
        .find(|unit| {
            unit.package_id == source_package.package.package_id && unit.target_kind == "lib" && unit.mode == "build"
        })
        .ok_or_else(|| RustUnitExecutionBlocker {
            class: "missing-patch-source-artifact".to_string(),
            message: format!("patch source {} has no supported lib derivation", source_package.source.package_id),
        })?;
    let consumer = graph
        .derivations
        .iter()
        .find(|unit| {
            unit.package_id == consumer_package.package_id
                && matches!(unit.target_kind.as_str(), "lib" | "bin")
                && unit.mode == "build"
        })
        .ok_or_else(|| RustUnitExecutionBlocker {
            class: "missing-patch-source-consumer".to_string(),
            message: format!(
                "patch source consumer {} has no supported lib/bin derivation",
                consumer_package.package_id
            ),
        })?;
    Ok(PatchSourceTopologyPlan {
        consumer_package,
        producer,
        consumer,
    })
}

struct PatchSourceDelegate<'a> {
    plan: &'a PatchSourceTopologyPlan<'a>,
    executions: Vec<RustUnitExecutionReceipt>,
    produced_artifacts: BTreeMap<String, PathBuf>,
}

impl SelectedUnitExecutionDelegate for PatchSourceDelegate<'_> {
    fn expected_unit(&self, index: usize) -> Option<&RustUnitDerivationSummary> {
        match index {
            0 => Some(self.plan.producer),
            1 => Some(self.plan.consumer),
            _ => None,
        }
    }

    fn is_unit_supported(&self, unit: &RustUnitDerivationSummary, _index: usize) -> bool {
        is_supported_target_unit(unit)
    }

    fn bind_unit(
        &mut self,
        _index: usize,
        selected: &RustUnitDerivationSummary,
    ) -> Result<Result<RustUnitDerivationSummary, RustUnitExecutionBlocker>, RunError> {
        bind_all_dependency_artifacts(selected, &self.produced_artifacts).map(Ok)
    }

    fn failure_blocker(
        &self,
        index: usize,
        selected: &RustUnitDerivationSummary,
        receipt: &RustUnitExecutionReceipt,
    ) -> Option<RustUnitExecutionBlocker> {
        if index == 0 {
            topology_unit_failed_blocker(
                receipt,
                "patch-source-producer-failed",
                format!("patch source producer {} did not execute successfully", selected.unit_id),
            )
        } else {
            topology_unit_failed_blocker(
                receipt,
                "patch-source-consumer-failed",
                format!("patch source consumer {} did not execute successfully", selected.unit_id),
            )
        }
    }

    fn record_success_outputs(
        &mut self,
        ctx: SelectedUnitSuccessContext<'_>,
    ) -> Result<Option<RustUnitExecutionBlocker>, RunError> {
        if ctx.index == 0 {
            let path = match produced_library_artifact_path(ctx.bound, ctx.options)? {
                Ok(path) => path,
                Err(blocker) => return Ok(Some(blocker)),
            };
            self.produced_artifacts.insert(ctx.selected.package_id.clone(), path);
        }
        Ok(None)
    }

    fn executions(&self) -> &[RustUnitExecutionReceipt] {
        &self.executions
    }

    fn push_execution(&mut self, receipt: RustUnitExecutionReceipt) {
        self.executions.push(receipt);
    }

    fn metadata_runs(&self) -> &[BuildScriptMetadataRunReceipt] {
        &[]
    }

    fn last_metadata_run(&self) -> Option<&BuildScriptMetadataRunReceipt> {
        None
    }
}

fn execute_patch_source_topology_plan(
    plan: &PatchSourceTopologyPlan<'_>,
    options: &RustUnitExecutionOptions,
) -> Result<(Vec<RustUnitExecutionReceipt>, Option<RustUnitExecutionBlocker>), RunError> {
    debug_assert!(!plan.producer.unit_id.is_empty());
    debug_assert!(!plan.consumer.unit_id.is_empty());
    let effects = match plan_selected_rust_unit_effects(&[plan.producer, plan.consumer]) {
        Ok(effects) => effects,
        Err(blocker) => return Ok((Vec::new(), Some(blocker))),
    };
    let mut delegate = PatchSourceDelegate {
        plan,
        executions: Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS),
        produced_artifacts: BTreeMap::new(),
    };
    let outcome = execute_selected_units_via_app(&effects, options, &mut delegate)?;
    Ok((delegate.executions, outcome.blocker))
}

fn validate_patch_source_topology_inputs(
    registry_sources: &NativeRegistrySourcePlanningSummary,
    package_planning: &NativePackageTargetPlanningSummary,
    graph: &UnitDerivationGraphSummary,
) -> Result<Option<RustPatchSourceTopologyExecutionReceipt>, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(registry_sources.sources.iter().all(|src| !src.package_id.is_empty()));
    debug_assert_eq!(graph.derivation_count, graph.derivations.len());
    if !registry_sources.ready {
        return patch_source_topology_receipt(
            "blocked",
            None,
            Vec::new(),
            Vec::new(),
            Some(RustUnitExecutionBlocker {
                class: "patch-source-planning-not-ready".to_string(),
                message: "native_registry_patch_source_topology_execution requires ready native_registry_patch_source_planning evidence".to_string(),
            }),
        )
        .map(Some);
    }
    if !package_planning.ready {
        return patch_source_topology_receipt(
            "blocked",
            None,
            Vec::new(),
            Vec::new(),
            Some(RustUnitExecutionBlocker {
                class: "native-package-planning-not-ready".to_string(),
                message: "native package/target planning is not ready; resolve planning blockers before patch-source topology execution".to_string(),
            }),
        )
        .map(Some);
    }
    if !graph.ready {
        return patch_source_topology_receipt(
            "blocked",
            None,
            Vec::new(),
            Vec::new(),
            Some(RustUnitExecutionBlocker {
                class: "unit-derivation-graph-blocked".to_string(),
                message: "unit_derivation_graph is not ready; resolve planning blockers before patch-source topology execution".to_string(),
            }),
        )
        .map(Some);
    }
    Ok(None)
}

pub(crate) fn execute_native_registry_patch_source_topology(
    native_registry_sources: &NativeRegistrySourcePlanningSummary,
    native_package_target_planning: &NativePackageTargetPlanningSummary,
    graph: &UnitDerivationGraphSummary,
    options: &RustUnitExecutionOptions,
) -> Result<RustPatchSourceTopologyExecutionReceipt, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!options.rustc.as_os_str().is_empty());
    debug_assert!(!options.output_root.as_os_str().is_empty());
    if let Some(receipt) =
        validate_patch_source_topology_inputs(native_registry_sources, native_package_target_planning, graph)?
    {
        return Ok(receipt);
    }
    let source_package = match patch_source_package(native_registry_sources, native_package_target_planning) {
        Ok(source_package) => source_package,
        Err(blocker) => return patch_source_topology_receipt("blocked", None, Vec::new(), Vec::new(), Some(blocker)),
    };
    let plan = match patch_source_topology_plan(&source_package, native_package_target_planning, graph) {
        Ok(plan) => plan,
        Err(blocker) => {
            let consumer_package_id = native_package_target_planning
                .packages
                .iter()
                .find(|package| {
                    package.package_id != source_package.package.package_id
                        && package.path_dependencies.iter().any(|dependency| {
                            manifest_paths_same(
                                &dependency.manifest_path,
                                Path::new(&source_package.source.manifest_path),
                            )
                        })
                })
                .map(|package| package.package_id.clone())
                .filter(|_package_id| {
                    matches!(blocker.class.as_str(), "missing-patch-source-artifact" | "missing-patch-source-consumer")
                });
            return patch_source_topology_receipt(
                "blocked",
                consumer_package_id,
                Vec::new(),
                Vec::new(),
                Some(blocker),
            );
        }
    };
    let (executions, blocker) = execute_patch_source_topology_plan(&plan, options)?;
    let status = if blocker.is_some() { "blocked" } else { "success" };
    let patch_packages = if executions.len() > UNIQUE_CANDIDATE_COUNT {
        vec![plan.producer.package_id.clone()]
    } else {
        Vec::new()
    };
    patch_source_topology_receipt(
        status,
        Some(plan.consumer_package.package_id.clone()),
        patch_packages,
        executions,
        blocker,
    )
}

fn validate_native_registry_topology_inputs(
    native_registry_sources: &NativeRegistrySourcePlanningSummary,
    graph: &UnitDerivationGraphSummary,
) -> Option<RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let registry_packages = graph
        .derivations
        .iter()
        .filter(|unit| unit.package_id.starts_with("registry+"))
        .map(|unit| unit.package_id.clone())
        .collect::<BTreeSet<_>>();
    if registry_packages.is_empty() {
        return None;
    }
    if !native_registry_sources.ready {
        let blocker_classes = native_registry_sources
            .blockers
            .iter()
            .map(|blocker| blocker.class.as_str())
            .collect::<Vec<_>>()
            .join(",");
        return Some(RustUnitExecutionBlocker {
            class: "native-registry-source-planning-blocked".to_string(),
            message: format!(
                "registry-backed topology execution requires ready native registry source facts; blockers: {blocker_classes}"
            ),
        });
    }
    let source_packages = native_registry_sources
        .sources
        .iter()
        .map(|source| source.package_id.clone())
        .collect::<BTreeSet<_>>();
    for package_id in registry_packages {
        if !source_packages.contains(&package_id) {
            return Some(RustUnitExecutionBlocker {
                class: "missing-native-registry-source-fact".to_string(),
                message: format!(
                    "registry-backed unit package {package_id} is not backed by native_registry_source_planning"
                ),
            });
        }
    }
    None
}

type NativeHostUnitIdentity = (String, String, String, String);
type NativeHostConsumerIdentity = (String, String, BTreeSet<RustHostArtifact>);

fn validate_native_host_unit_identities(
    native_units: &BTreeSet<NativeHostUnitIdentity>,
    graph_units: &BTreeSet<NativeHostUnitIdentity>,
) -> Option<RustUnitExecutionBlocker> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(native_units.iter().all(|unit| !unit.0.is_empty()));
    debug_assert!(graph_units.iter().all(|unit| !unit.0.is_empty()));
    for native_unit in native_units {
        if !graph_units.contains(native_unit) {
            return Some(RustUnitExecutionBlocker {
                class: "missing-native-host-derivation".to_string(),
                message: format!(
                    "native host unit {} for package {} is absent from unit_derivation_graph",
                    native_unit.0, native_unit.1
                ),
            });
        }
    }
    for graph_unit in graph_units {
        if !native_units.contains(graph_unit) {
            return Some(RustUnitExecutionBlocker {
                class: "non-native-host-derivation".to_string(),
                message: format!(
                    "host derivation {} for package {} is not backed by native_host_unit_graph_planning",
                    graph_unit.0, graph_unit.1
                ),
            });
        }
    }
    None
}

fn validate_native_host_consumer_identities(
    native_consumers: &BTreeMap<String, NativeHostConsumerIdentity>,
    graph_consumers: &BTreeMap<String, NativeHostConsumerIdentity>,
) -> Option<RustUnitExecutionBlocker> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(native_consumers.keys().all(|key| !key.is_empty()));
    debug_assert!(graph_consumers.keys().all(|key| !key.is_empty()));
    for (key, (unit_id, package_id, native_artifacts)) in native_consumers {
        let Some((_, graph_artifacts)) = graph_consumers.get_key_value(key) else {
            return Some(RustUnitExecutionBlocker {
                class: "missing-native-host-consumer-derivation".to_string(),
                message: format!(
                    "native host-artifact consumer {unit_id} for package {package_id} is absent from unit_derivation_graph"
                ),
            });
        };
        for artifact in native_artifacts {
            if !graph_artifacts.2.contains(artifact) {
                return Some(RustUnitExecutionBlocker {
                    class: "missing-native-host-artifact-binding".to_string(),
                    message: format!(
                        "native host artifact from package {} is absent from derivation consumer {unit_id}",
                        artifact.package_id
                    ),
                });
            }
        }
    }
    for (key, (unit_id, package_id, _artifacts)) in graph_consumers {
        if !native_consumers.contains_key(key) {
            return Some(RustUnitExecutionBlocker {
                class: "non-native-host-artifact-consumer".to_string(),
                message: format!(
                    "host-artifact consumer {unit_id} for package {package_id} is not backed by native_host_unit_graph_planning"
                ),
            });
        }
    }
    None
}

fn validate_native_host_artifact_topology_inputs(
    native_host_graph: &NativeHostUnitGraphPlanningSummary,
    graph: &UnitDerivationGraphSummary,
    execution_context: &str,
) -> Option<RustUnitExecutionBlocker> {
    debug_assert!(!execution_context.is_empty());
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    if !native_host_graph.ready {
        return Some(RustUnitExecutionBlocker {
            class: "native-host-unit-graph-blocked".to_string(),
            message: format!(
                "native_host_unit_graph_planning is not ready; resolve native host graph blockers before {execution_context} execution"
            ),
        });
    }
    if !graph.ready {
        return None;
    }
    let graph_host_units = graph
        .derivations
        .iter()
        .filter(|unit| is_supported_host_unit(unit))
        .map(|unit| (unit.unit_id.clone(), unit.package_id.clone(), unit.target_name.clone(), unit.target_kind.clone()))
        .collect::<BTreeSet<_>>();
    let native_host_units = native_host_graph
        .host_units
        .iter()
        .map(|unit| (unit.unit_id.clone(), unit.package_id.clone(), unit.target_name.clone(), unit.target_kind.clone()))
        .collect::<BTreeSet<_>>();
    if let Some(blocker) = validate_native_host_unit_identities(&native_host_units, &graph_host_units) {
        return Some(blocker);
    }
    let graph_consumers = graph
        .derivations
        .iter()
        .filter(|unit| is_supported_target_unit(unit) && !unit.consumed_host_artifacts.is_empty())
        .map(|unit| {
            let artifacts = unit.consumed_host_artifacts.iter().cloned().collect::<BTreeSet<_>>();
            (unit.unit_id.clone(), (unit.unit_id.clone(), unit.package_id.clone(), artifacts))
        })
        .collect::<BTreeMap<_, _>>();
    let native_consumers = native_host_graph
        .target_consumers
        .iter()
        .filter(|unit| !unit.consumed_host_artifacts.is_empty())
        .map(|unit| {
            let artifacts = unit.consumed_host_artifacts.iter().cloned().collect::<BTreeSet<_>>();
            (unit.unit_id.clone(), (unit.unit_id.clone(), unit.package_id.clone(), artifacts))
        })
        .collect::<BTreeMap<_, _>>();
    validate_native_host_consumer_identities(&native_consumers, &graph_consumers)
}

struct HostArtifactTopologyIndices {
    host: Vec<usize>,
    target: Vec<usize>,
    host_producers: BTreeMap<String, usize>,
}

fn host_artifact_topology_indices(
    graph: &UnitDerivationGraphSummary,
) -> Result<HostArtifactTopologyIndices, RustUnitExecutionBlocker> {
    debug_assert!(graph.ready);
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    let host = graph
        .derivations
        .iter()
        .enumerate()
        .filter_map(|(index, unit)| is_supported_host_unit(unit).then_some(index))
        .collect::<Vec<_>>();
    if host.is_empty() {
        return Err(RustUnitExecutionBlocker {
            class: "missing-host-artifact-unit".to_string(),
            message: "unit_derivation_graph does not contain supported proc-macro/custom-build host units".to_string(),
        });
    }
    let host_producers = host
        .iter()
        .map(|index| (graph.derivations[*index].package_id.clone(), *index))
        .collect::<BTreeMap<_, _>>();
    let mut target = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for (index, unit) in graph.derivations.iter().enumerate() {
        if !is_supported_target_unit(unit) || unit.consumed_host_artifacts.is_empty() {
            continue;
        }
        for artifact in &unit.consumed_host_artifacts {
            if !host_producers.contains_key(&artifact.package_id) {
                return Err(RustUnitExecutionBlocker {
                    class: "missing-host-artifact-producer".to_string(),
                    message: format!(
                        "no supported host producer unit for host artifact package {}",
                        artifact.package_id
                    ),
                });
            }
        }
        target.push(index);
    }
    if target.is_empty() {
        return Err(RustUnitExecutionBlocker {
            class: "missing-host-artifact-consumer".to_string(),
            message: "unit_derivation_graph does not contain target units that consume host artifacts".to_string(),
        });
    }
    Ok(HostArtifactTopologyIndices {
        host,
        target,
        host_producers,
    })
}

fn host_artifact_target_execution_order(
    graph: &UnitDerivationGraphSummary,
    indices: &HostArtifactTopologyIndices,
) -> Result<Vec<usize>, RustUnitExecutionBlocker> {
    debug_assert!(!indices.target.is_empty());
    debug_assert!(!indices.host.is_empty());
    let selected = indices.target.iter().copied().collect::<BTreeSet<_>>();
    let lib_producers = indices
        .target
        .iter()
        .filter_map(|index| {
            let unit = &graph.derivations[*index];
            (unit.target_kind == "lib").then(|| (unit.package_id.clone(), *index))
        })
        .collect::<BTreeMap<_, _>>();
    let mut edges = BTreeMap::<usize, Vec<usize>>::new();
    for index in &indices.target {
        let unit = &graph.derivations[*index];
        let mut dependencies = Vec::with_capacity(unit.dependency_artifacts.len());
        for dependency in &unit.dependency_artifacts {
            if indices.host_producers.contains_key(&dependency.package_id) {
                continue;
            }
            let producer_index =
                lib_producers.get(&dependency.package_id).copied().ok_or_else(|| RustUnitExecutionBlocker {
                    class: "missing-dependency-producer".to_string(),
                    message: format!(
                        "no supported target producer lib unit for dependency package {}",
                        dependency.package_id
                    ),
                })?;
            if selected.contains(&producer_index) && producer_index != *index {
                dependencies.push(producer_index);
            }
        }
        dependencies.sort_unstable();
        dependencies.dedup();
        insert_btree_entry_with_bound(&mut edges, *index, dependencies, graph.derivations.len());
    }
    topologically_order_units(&indices.target, &edges, graph)
}

struct HostArtifactTopologyDelegate<'a> {
    graph: &'a UnitDerivationGraphSummary,
    host_indices: &'a [usize],
    target_order: &'a [usize],
    state: RustUnitTopologyExecutionState,
    target_artifacts: BTreeMap<String, PathBuf>,
}

impl SelectedUnitExecutionDelegate for HostArtifactTopologyDelegate<'_> {
    fn expected_unit(&self, index: usize) -> Option<&RustUnitDerivationSummary> {
        if let Some(&graph_index) = self.host_indices.get(index) {
            return self.graph.derivations.get(graph_index);
        }
        let target_offset = index.checked_sub(self.host_indices.len())?;
        self.target_order
            .get(target_offset)
            .and_then(|graph_index| self.graph.derivations.get(*graph_index))
    }

    fn is_unit_supported(&self, unit: &RustUnitDerivationSummary, index: usize) -> bool {
        if index < self.host_indices.len() {
            is_supported_host_unit(unit)
        } else {
            is_supported_target_unit(unit)
        }
    }

    fn bind_unit(
        &mut self,
        index: usize,
        selected: &RustUnitDerivationSummary,
    ) -> Result<Result<RustUnitDerivationSummary, RustUnitExecutionBlocker>, RunError> {
        let mut executable = match bind_all_host_artifacts_with_index(selected, &self.state.host_artifacts) {
            Ok(unit) => unit,
            Err(blocker) => return Ok(Err(blocker)),
        };
        executable = match bind_all_build_script_metadata_with_index(&executable, &self.state.build_script_metadata) {
            Ok(unit) => unit,
            Err(blocker) => return Ok(Err(blocker)),
        };
        if index >= self.host_indices.len() && !executable.dependency_artifacts.is_empty() {
            executable = bind_all_dependency_artifacts(&executable, &self.target_artifacts)?;
        }
        Ok(Ok(executable))
    }

    fn failure_blocker(
        &self,
        index: usize,
        selected: &RustUnitDerivationSummary,
        receipt: &RustUnitExecutionReceipt,
    ) -> Option<RustUnitExecutionBlocker> {
        if index < self.host_indices.len() {
            topology_unit_failed_blocker(
                receipt,
                "host-unit-failed",
                format!("host unit {} did not execute successfully", selected.unit_id),
            )
        } else {
            topology_unit_failed_blocker(
                receipt,
                "target-unit-failed",
                format!("target unit {} did not execute successfully", selected.unit_id),
            )
        }
    }

    fn record_success_outputs(
        &mut self,
        ctx: SelectedUnitSuccessContext<'_>,
    ) -> Result<Option<RustUnitExecutionBlocker>, RunError> {
        if ctx.index < self.host_indices.len() {
            let mut inputs = TopologyUnitExecutionInputs {
                options: ctx.options,
                unit: ctx.selected,
                state: &mut self.state,
            };
            let observed_compiler = ctx.process_attempts.last();
            let compiler_effect = ctx.primary.or_else(|| observed_compiler.map(|attempt| &attempt.effect));
            let admission = compiler_effect.map(|compiler| BuildScriptAdmissionContext {
                planned: ctx.planned,
                primary: compiler,
                observed_compiler: observed_compiler.map(|attempt| &attempt.observation),
                restored_compiler: ctx.restored_compiler,
            });
            let mut script_attempts = Vec::new();
            let outcome = match produced_host_artifact_path(ctx.selected, ctx.options)? {
                Ok(path) => record_host_topology_outputs(
                    &mut inputs,
                    ctx.bound,
                    path,
                    admission.as_ref(),
                    &mut script_attempts,
                    ctx.cache,
                    ctx.postprocess_failure,
                )?,
                Err(blocker) => Some(blocker),
            };
            ctx.process_attempts.extend(script_attempts);
            return Ok(outcome);
        }
        if ctx.selected.target_kind == "lib" {
            let path = match produced_library_artifact_path(ctx.bound, ctx.options)? {
                Ok(path) => path,
                Err(blocker) => return Ok(Some(blocker)),
            };
            self.target_artifacts.insert(ctx.selected.package_id.clone(), path);
        }
        Ok(None)
    }

    fn executions(&self) -> &[RustUnitExecutionReceipt] {
        &self.state.executions
    }

    fn push_execution(&mut self, receipt: RustUnitExecutionReceipt) {
        self.state.executions.push(receipt);
    }

    fn metadata_runs(&self) -> &[BuildScriptMetadataRunReceipt] {
        &self.state.metadata_runs
    }

    fn last_metadata_run(&self) -> Option<&BuildScriptMetadataRunReceipt> {
        self.state.metadata_runs.last()
    }
}

pub(crate) fn execute_rust_host_artifact_topology(
    native_registry_sources: &NativeRegistrySourcePlanningSummary,
    native_host_graph: &NativeHostUnitGraphPlanningSummary,
    graph: &UnitDerivationGraphSummary,
    options: &RustUnitExecutionOptions,
) -> Result<RustUnitHostArtifactTopologyExecutionReceipt, RunError> {
    debug_assert!(!options.rustc.as_os_str().is_empty());
    debug_assert!(!options.output_root.as_os_str().is_empty());
    if let Some(blocker) = validate_native_registry_topology_inputs(native_registry_sources, graph) {
        return host_artifact_topology_receipt("blocked", Vec::new(), Vec::new(), Some(blocker));
    }
    if let Some(blocker) = validate_native_host_artifact_topology_inputs(native_host_graph, graph, "host-artifact") {
        return host_artifact_topology_receipt("blocked", Vec::new(), Vec::new(), Some(blocker));
    }
    if !graph.ready {
        return host_artifact_topology_receipt(
            "blocked",
            Vec::new(),
            Vec::new(),
            Some(RustUnitExecutionBlocker {
                class: "unit-derivation-graph-blocked".to_string(),
                message: "unit_derivation_graph is not ready; resolve planning blockers before host-artifact execution"
                    .to_string(),
            }),
        );
    }
    let indices = match host_artifact_topology_indices(graph) {
        Ok(indices) => indices,
        Err(blocker) => return host_artifact_topology_receipt("blocked", Vec::new(), Vec::new(), Some(blocker)),
    };
    let target_order = match host_artifact_target_execution_order(graph, &indices) {
        Ok(order) => order,
        Err(blocker) => return host_artifact_topology_receipt("blocked", Vec::new(), Vec::new(), Some(blocker)),
    };
    let selected = indices.host.iter().chain(&target_order).map(|index| &graph.derivations[*index]).collect::<Vec<_>>();
    let effects = match plan_selected_rust_unit_effects(&selected) {
        Ok(effects) => effects,
        Err(blocker) => return host_artifact_topology_receipt("blocked", Vec::new(), Vec::new(), Some(blocker)),
    };
    let mut delegate = HostArtifactTopologyDelegate {
        graph,
        host_indices: &indices.host,
        target_order: &target_order,
        state: RustUnitTopologyExecutionState::default(),
        target_artifacts: BTreeMap::new(),
    };
    delegate.state.executions.reserve(effects.len());
    let outcome = execute_selected_units_via_app(&effects, options, &mut delegate)?;
    if let Some(blocker) = outcome.blocker {
        return host_artifact_topology_receipt(
            "blocked",
            delegate.state.executions,
            delegate.state.metadata_runs,
            Some(blocker),
        );
    }
    host_artifact_topology_receipt("success", delegate.state.executions, delegate.state.metadata_runs, None)
}

fn topologically_order_units(
    roots: &[usize],
    edges: &BTreeMap<usize, Vec<usize>>,
    graph: &UnitDerivationGraphSummary,
) -> Result<Vec<usize>, RustUnitExecutionBlocker> {
    debug_assert!(roots.iter().all(|index| *index < graph.derivations.len()));
    debug_assert!(edges.keys().all(|index| *index < graph.derivations.len()));
    let mut participants = BTreeSet::new();
    participants.extend(roots.iter().copied());
    for (index, dependencies) in edges {
        participants.insert(*index);
        participants.extend(dependencies.iter().copied());
    }
    let mut indices_by_id = BTreeMap::new();
    let mut units = Vec::with_capacity(participants.len());
    for index in participants {
        let unit = &graph.derivations[index];
        let execution_rank = u32::try_from(index).map_err(|_| RustUnitExecutionBlocker {
            class: "unit-limit".to_string(),
            message: "selected Rust topology exceeds the execution rank bound".to_string(),
        })?;
        indices_by_id.insert(unit.unit_id.clone(), index);
        units.push(mantle_rust_plan_core::ExistingTopologyUnit {
            unit_id: unit.unit_id.clone(),
            dependencies: edges
                .get(&index)
                .into_iter()
                .flatten()
                .map(|dependency| graph.derivations[*dependency].unit_id.clone())
                .collect(),
            execution_rank,
        });
    }
    let roots = roots.iter().map(|index| graph.derivations[*index].unit_id.clone()).collect::<Vec<_>>();
    let ordered = mantle_rust_plan_core::order_existing_unit_topology(&roots, &units).map_err(|blocker| {
        RustUnitExecutionBlocker {
            class: blocker.code,
            message: blocker.message,
        }
    })?;
    Ok(ordered.into_iter().map(|unit_id| indices_by_id[&unit_id]).collect())
}
