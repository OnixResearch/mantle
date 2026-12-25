#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use crunch_bootstrap_core::StagexMaterializationPlan;
use crunch_bootstrap_core::stagex_plan_digest_blake3;
use serde::Serialize;

use crate::protected_exec::OutputPromotionRecord;
use crate::protected_exec::PromotedExecutable;
use crate::protected_exec::ProtectedExecPolicy;
use crate::protected_exec::ProtectedSeccompAuditEvent;
use crate::protected_exec::blake3_file_hex;
use crate::protected_exec_seccomp::ProtectedSeccompSupervisor;
use crate::protected_exec_seccomp::install_current_thread_exec_supervisor;

mod manifest;
mod plan;
mod verify;

#[cfg(test)]
mod tests;

use manifest::update_length_bound_bytes;
use manifest::validate_stage0_optional_inputs;
use manifest::validate_transition_manifest_fields;
use plan::build_transition_plan;
use plan::planned_transition_executables;
use plan::promotion_stage_ids;
use verify::TransitionAuditReports;
use verify::validate_transition_audit;

pub(crate) const STAGEX_TRANSITION_REPORT_SCHEMA_V1: &str = "mantle-stagex-protected-transition-report-v1";
pub(crate) const HEX0_REPRODUCTION_STAGE_ID: &str = "hex0-reproduction";
pub(crate) const KAEM_MATERIALIZATION_STAGE_ID: &str = "kaem-materialization";
pub(crate) const KAEM_SMOKE_STAGE_ID: &str = "kaem-smoke";
pub(crate) const MES_M2_STAGE_ID: &str = "mes-m2-materialization";
pub(crate) const MES_M2_SMOKE_STAGE_ID: &str = "mes-m2-smoke";
pub(crate) const MES_NYACC_STAGE_ID: &str = "mes-nyacc-regeneration";
pub(crate) const MES_RUNTIME_STAGE_ID: &str = "mes-runtime-materialization";
pub(crate) const TINYCC_MES_STAGE_ID: &str = "tinycc-mes-materialization";
pub(crate) const TINYCC_RUNTIME_STAGE_ID: &str = "tinycc-runtime-refresh";
pub(crate) const TINYCC_BOOT0_STAGE_ID: &str = "tinycc-boot0-materialization";
pub(crate) const TINYCC_BOOT0_SMOKE_STAGE_ID: &str = "tinycc-boot0-smoke";
pub(crate) const TINYCC_FINAL_STAGE_ID: &str = "tinycc-final-materialization";
pub(crate) const TINYCC_FINAL_SMOKE_STAGE_ID: &str = "tinycc-final-smoke";
pub(crate) const TINYCC27_RUNTIME_STAGE_ID: &str = "tinycc27-runtime-refresh";
pub(crate) const TINYCC27_BUILD_STAGE_ID: &str = "tinycc27-materialization";
pub(crate) const TINYCC27_SMOKE_STAGE_ID: &str = "tinycc27-smoke";
pub(crate) const MAKE_RECIPE_RUNNER_STAGE_ID: &str = "make-recipe-runner-materialization";
pub(crate) const MAKE_BUILD_STAGE_ID: &str = "make-materialization";
pub(crate) const MAKE_SMOKE_STAGE_ID: &str = "make-smoke";
pub(crate) const GNU_PATCH_BUILD_STAGE_ID: &str = "gnu-patch-materialization";
pub(crate) const GNU_PATCH_SMOKE_STAGE_ID: &str = "gnu-patch-smoke";
pub(crate) const GZIP_GENERATOR_BUILD_STAGE_ID: &str = "gzip-generator-materialization";
pub(crate) const GZIP_GENERATOR_RUN_STAGE_ID: &str = "gzip-generator-execution";
pub(crate) const GZIP_BUILD_STAGE_ID: &str = "gzip-materialization";
pub(crate) const GZIP_SMOKE_STAGE_ID: &str = "gzip-smoke";
pub(crate) const TAR_BUILD_STAGE_ID: &str = "tar-materialization";
pub(crate) const TAR_SMOKE_STAGE_ID: &str = "tar-smoke";
pub(crate) const SED_BUILD_STAGE_ID: &str = "sed-materialization";
pub(crate) const SED_SMOKE_STAGE_ID: &str = "sed-smoke";
pub(crate) const BZIP2_REWRITE_STAGE_ID: &str = "bzip2-source-rewrite";
pub(crate) const BZIP2_BUILD_STAGE_ID: &str = "bzip2-materialization";
pub(crate) const BZIP2_SMOKE_STAGE_ID: &str = "bzip2-smoke";
pub(crate) const COREUTILS_PATCH_STAGE_ID: &str = "coreutils-source-patch";
pub(crate) const COREUTILS_BUILD_STAGE_ID: &str = "coreutils-materialization";
pub(crate) const COREUTILS_SMOKE_STAGE_ID: &str = "coreutils-smoke";
pub(crate) const OYACC_PATCH_STAGE_ID: &str = "oyacc-source-patch";
pub(crate) const OYACC_BUILD_STAGE_ID: &str = "oyacc-materialization";
pub(crate) const OYACC_SMOKE_STAGE_ID: &str = "oyacc-smoke";
pub(crate) const BASH_BUILD_STAGE_ID: &str = "bash-materialization";
pub(crate) const BASH_SMOKE_STAGE_ID: &str = "bash-smoke";
pub(crate) const TCC_MUSL_PREP_BUILD_STAGE_ID: &str = "tcc-musl-prep-materialization";
pub(crate) const TCC_MUSL_PREP_SMOKE_STAGE_ID: &str = "tcc-musl-prep-smoke";
pub(crate) const MUSL_BUILD_STAGE_ID: &str = "musl-materialization";
pub(crate) const MUSL_SMOKE_STAGE_ID: &str = "musl-smoke";
pub(crate) const TCC_MUSL_BUILD_STAGE_ID: &str = "tcc-musl-materialization";
pub(crate) const TCC_MUSL_SMOKE_STAGE_ID: &str = "tcc-musl-smoke";
pub(crate) const MUSL_PASS2_BUILD_STAGE_ID: &str = "musl-pass2-materialization";
pub(crate) const MUSL_PASS2_SMOKE_STAGE_ID: &str = "musl-pass2-smoke";
pub(crate) const TCC_MUSL_V2_BUILD_STAGE_ID: &str = "tcc-musl-v2-materialization";
pub(crate) const TCC_MUSL_V2_SMOKE_STAGE_ID: &str = "tcc-musl-v2-smoke";
pub(crate) const TCC_MUSL_V2_EXECUTION_STAGE_ID: &str = "tcc-musl-v2-execution";
pub(crate) const TCC_SELFHOST_BUILD_STAGE_ID: &str = "tcc-musl-selfhost-build";
pub(crate) const TCC_SELFHOST_SMOKE_STAGE_ID: &str = "tcc-musl-selfhost-smoke";
pub(crate) const MUSL_NATIVE_BUILD_STAGE_ID: &str = "musl-native-materialization";
pub(crate) const MUSL_NATIVE_SMOKE_STAGE_ID: &str = "musl-native-smoke";
pub(crate) const MUSL_NATIVE_EXECUTION_STAGE_ID: &str = "musl-native-execution";
pub(crate) const M4_BUILD_STAGE_ID: &str = "m4-materialization";
pub(crate) const M4_SMOKE_STAGE_ID: &str = "m4-smoke";
pub(crate) const DIFFUTILS_BUILD_STAGE_ID: &str = "diffutils-materialization";
pub(crate) const DIFFUTILS_SMOKE_STAGE_ID: &str = "diffutils-smoke";
pub(crate) const GREP_BUILD_STAGE_ID: &str = "grep-materialization";
pub(crate) const GREP_SMOKE_STAGE_ID: &str = "grep-smoke";
pub(crate) const GAWK_BUILD_STAGE_ID: &str = "gawk-materialization";
pub(crate) const GAWK_SMOKE_STAGE_ID: &str = "gawk-smoke";
pub(crate) const BISON_BUILD_STAGE_ID: &str = "bison-materialization";
pub(crate) const BISON_SMOKE_STAGE_ID: &str = "bison-smoke";
pub(crate) const FLEX_BUILD_STAGE_ID: &str = "flex-materialization";
pub(crate) const FLEX_SMOKE_STAGE_ID: &str = "flex-smoke";
pub(crate) const BASH_FULL_GENERATOR_BUILD_STAGE_ID: &str = "bash-full-generator-materialization";
pub(crate) const BASH_FULL_GENERATOR_RUN_STAGE_ID: &str = "bash-full-generator-execution";
pub(crate) const BASH_FULL_BUILD_STAGE_ID: &str = "bash-full-materialization";
pub(crate) const BASH_FULL_SMOKE_STAGE_ID: &str = "bash-full-smoke";
pub(crate) const BINUTILS_CANONICALIZER_BUILD_STAGE_ID: &str = "binutils-canonicalizer-materialization";
pub(crate) const BINUTILS_HELPER_BUILD_STAGE_ID: &str = "binutils-helper-materialization";
pub(crate) const BINUTILS_GENERATOR_BUILD_STAGE_ID: &str = "binutils-generator-materialization";
pub(crate) const BINUTILS_COMPONENT_BUILD_STAGE_ID: &str = "binutils-component-materialization";
pub(crate) const BINUTILS_INSTALL_STAGE_ID: &str = "binutils-install-materialization";
pub(crate) const BINUTILS_INSTALL_SMOKE_STAGE_ID: &str = "binutils-install-smoke";
const BINUTILS_EXECUTED_COREUTILS_TOOL_COUNT: usize = 20;
const BINUTILS_BASH_COUNT_BOUNDS: [u32; 2] = [7_619, 7_627];
const BINUTILS_MKDIR_EXEC_COUNT_BOUNDS: [u32; 2] = [5_377, 5_425];
const _: () = {
    assert!(BINUTILS_BASH_COUNT_BOUNDS[0] > 0);
    assert!(BINUTILS_BASH_COUNT_BOUNDS[0] <= BINUTILS_BASH_COUNT_BOUNDS[1]);
    assert!(BINUTILS_MKDIR_EXEC_COUNT_BOUNDS[0] > 0);
    assert!(BINUTILS_MKDIR_EXEC_COUNT_BOUNDS[0] <= BINUTILS_MKDIR_EXEC_COUNT_BOUNDS[1]);
};
const BINUTILS_EXECUTED_COREUTILS_TOOL_NAMES: [&str; BINUTILS_EXECUTED_COREUTILS_TOOL_COUNT] = [
    "cat", "chmod", "cp", "echo", "install", "ln", "ls", "mkdir", "mv", "rm", "rmdir", "sort", "test", "head", "wc",
    "basename", "dirname", "tr", "expr", "touch",
];
const BINUTILS_INSTALL_SMOKE_EXECUTED_TOOL_COUNT: usize = 8;
const BINUTILS_INSTALL_SMOKE_EXECUTED_TOOL_NAMES: [&str; BINUTILS_INSTALL_SMOKE_EXECUTED_TOOL_COUNT] =
    ["as", "ld", "ar", "ranlib", "nm", "objcopy", "objdump", "readelf"];
const TCC_MUSL_V2_CANONICAL_AUTHORIZATION_ID: &str = "planned:tcc-musl-v2-materialization:exec:tcc-musl-v2-smoke:tcc";
const M4_CANONICAL_AUTHORIZATION_ID: &str = "planned:m4-materialization:exec:m4-smoke:m4";
const GREP_RUNNER_CANONICAL_AUTHORIZATION_ID: &str = "planned:grep-materialization:exec:grep-smoke:grep";
const GAWK_CANONICAL_AUTHORIZATION_ID: &str = "planned:gawk-materialization:exec:gawk-smoke:gawk";
const BISON_CANONICAL_AUTHORIZATION_ID: &str = "planned:bison-materialization:exec:bison-smoke:bison";
const FLEX_CANONICAL_AUTHORIZATION_ID: &str = "planned:flex-materialization:exec:flex-smoke:flex";
const FLEX_LIBFL_CONSUMER_CANONICAL_AUTHORIZATION_ID: &str =
    "planned:flex-materialization:exec:flex-smoke:libfl-consumer";
const MAKE_CANONICAL_AUTHORIZATION_ID: &str = "planned:make-materialization:exec:make-smoke:make";
const BASH_FULL_GENERATOR_CANONICAL_AUTHORIZATION_ID: &str =
    "planned:bash-full-generator-materialization:exec:bash-full-generator-execution:mkbuiltins";
const BASH_FULL_CANONICAL_AUTHORIZATION_ID: &str = "planned:bash-full-materialization:exec:bash-full-smoke:bash-full";
pub(crate) const HEX0_SEED_BLAKE3: &str = "cf21608d883b8bdcc1fa6438703630f2fa496cf74d483ce351f876c0656ecf80";
pub(crate) const HEX0_SOURCE_BLAKE3: &str = "0fb23576a10b41df29c165e39514f18c411da96ae71873a6a2e2f0b1d94de614";
pub(crate) const KAEM_SOURCE_BLAKE3: &str = "5a56b4164dca4d1e03ba35bc8ce4b418a0de2baf1cb9e6a0912607e26532d30d";
pub(crate) const EMPTY_KAEM_SMOKE_SOURCE_BLAKE3: &str =
    "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";
pub(crate) const KAEM_OUTPUT_BLAKE3: &str = "edc664d028b349824cc8c66030a8883b81bdc03d07bc871e44e60ecb4311ab2a";

const HEX0_SEED_BYTES: u32 = 229;
const KIB_BYTES: u64 = 1_024;
const MIB_BYTES: u64 = KIB_BYTES * KIB_BYTES;
const AUDIT_SEED_MAX_KIB: u64 = 4;
const AUDIT_SEED_MAX_BYTES: u64 = AUDIT_SEED_MAX_KIB * KIB_BYTES;
const SOURCE_FILE_MAX_KIB: u64 = 256;
const SOURCE_FILE_MAX_BYTES: u64 = SOURCE_FILE_MAX_KIB * KIB_BYTES;
const GENERATED_EXECUTABLE_MAX_MIB: u64 = 4;
const GENERATED_EXECUTABLE_MAX_BYTES: u64 = GENERATED_EXECUTABLE_MAX_MIB * MIB_BYTES;
const LINEAGE_MANIFEST_MAX_MIB: u64 = 1;
const LINEAGE_MANIFEST_MAX_BYTES: u64 = LINEAGE_MANIFEST_MAX_MIB * MIB_BYTES;
const STAGE_TIMEOUT_MS: u64 = 30_000;
const STAGE0_STAGE_TIMEOUT_MS: u64 = 120_000;
const MILLISECONDS_PER_SECOND: u64 = 1_000;
const SECONDS_PER_MINUTE: u64 = 60;
const MES_STAGE_TIMEOUT_MINUTES: u64 = 10;
const MES_STAGE_TIMEOUT_MS: u64 = MES_STAGE_TIMEOUT_MINUTES * SECONDS_PER_MINUTE * MILLISECONDS_PER_SECOND;
const MES_OUTPUT_MAX_MIB: u64 = 64;
const MES_OUTPUT_MAX_BYTES: u64 = MES_OUTPUT_MAX_MIB * MIB_BYTES;
const STAGE_JOB_COUNT: u32 = 1;
const TRANSITION_STAGE_COUNT_MAX: u32 = 3;
const TRANSITION_WITH_STAGE0_STAGE_COUNT_MAX: u32 = 97;
const TINYCC_LINK_CHILD_EVENT_COUNT: usize = 5;
const MAKE_RECIPE_CHILD_EVENT_COUNT: usize = 1;
const GZIP_GZIP_SMOKE_EVENT_COUNT: usize = 2;
const PROCESS_POLL_MS: u64 = 10;
const AUDIT_FLUSH_WAIT_MS: u64 = 50;
const GENERATED_LAUNCH_MAX_ATTEMPTS: u32 = 16;
const GENERATED_LAUNCH_RETRY_DELAY_MS: u64 = 20;
const PROCESS_STDERR_MAX_KIB: u64 = 4;
const PROCESS_STDERR_MAX_BYTES: u64 = PROCESS_STDERR_MAX_KIB * KIB_BYTES;
const EXECUTABLE_MODE_OWNER_ONLY: u32 = 0o700;
const ETXTBSY_EXIT_CODE: i32 = 126;
const ETXTBSY_STDERR_MARKER: &str = "Text file busy";
const KAEM_SMOKE_MARKER: &[u8] = b"kaem-smoke-success\n";
const EXPECTED_AUDIT_EVENT_COUNT: usize = 3;
const SOURCE_STATE_DOMAIN: &[u8] = b"mantle-stagex-transition-source-state-v1\0";
const REPORT_FILE_NAME: &str = "transition-report.json";
const PLAN_FILE_NAME: &str = "transition-plan.json";
const AUDIT_FILE_NAME: &str = "protected-exec-audit.json";
const FAILURE_AUDIT_FILE_NAME: &str = "protected-exec-audit-failure.json";

fn write_protected_exec_audit(
    path: &std::path::Path,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let receipt = crate::protected_exec::ProtectedExecAuditReceipt::new(events.to_vec());
    write_json_create_new(path, &receipt)
}

#[derive(Debug, Clone)]
pub(crate) struct StagexTransitionRequest<'a> {
    pub seed_path: &'a Path,
    pub hex0_source_path: &'a Path,
    pub kaem_source_path: &'a Path,
    pub lineage_manifest_path: &'a Path,
    pub source_bundle_path: Option<&'a Path>,
    pub stage0_answers_path: Option<&'a Path>,
    pub scratch_dir: &'a Path,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct StagexTransitionReport {
    pub schema_version: String,
    pub status: String,
    pub plan_digest_blake3: String,
    pub source_state_digest_blake3: String,
    pub seed_digest_blake3: String,
    pub reproduced_hex0_digest_blake3: String,
    pub kaem_digest_blake3: String,
    pub kaem_smoke_digest_blake3: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage0_full: Option<crate::stagex_stage0_full::Stage0FullInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mes_m2: Option<crate::stagex_mes::MesM2InventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mes_runtime: Option<crate::stagex_mes_lib::MesRuntimeInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tinycc_sources: Option<crate::stagex_tinycc::TinyccSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tinycc_runtime: Option<crate::stagex_tinycc::TccMesInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tinycc27_sources: Option<crate::stagex_tinycc27::Tinycc27SourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tinycc27_runtime: Option<crate::stagex_tinycc27::Tinycc27InventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub make_sources: Option<crate::stagex_make::MakeSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub make_runtime: Option<crate::stagex_make::MakeInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gnu_patch_sources: Option<crate::stagex_gnu_patch::GnuPatchSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gnu_patch_runtime: Option<crate::stagex_gnu_patch::GnuPatchInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gzip_sources: Option<crate::stagex_gzip::GzipSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gzip_runtime: Option<crate::stagex_gzip::GzipInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tar_sources: Option<crate::stagex_tar::TarSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tar_runtime: Option<crate::stagex_tar::TarInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sed_sources: Option<crate::stagex_sed::SedSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sed_runtime: Option<crate::stagex_sed::SedInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bzip2_sources: Option<crate::stagex_bzip2::Bzip2SourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bzip2_runtime: Option<crate::stagex_bzip2::Bzip2InventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coreutils_sources: Option<crate::stagex_coreutils::CoreutilsSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coreutils_runtime: Option<crate::stagex_coreutils::CoreutilsInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oyacc_sources: Option<crate::stagex_oyacc::OyaccSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oyacc_runtime: Option<crate::stagex_oyacc::OyaccInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_sources: Option<crate::stagex_bash::BashSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_runtime: Option<crate::stagex_bash::BashInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcc_musl_prep_runtime: Option<crate::stagex_tcc_musl_prep::TccMuslPrepInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub musl_sources: Option<crate::stagex_musl::MuslSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub musl_runtime: Option<crate::stagex_musl::MuslInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcc_musl_runtime: Option<crate::stagex_tcc_musl::TccMuslInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub musl_pass2_runtime: Option<crate::stagex_musl::MuslInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcc_musl_v2_runtime: Option<crate::stagex_tcc_musl_v2::InventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcc_selfhost_runtime: Option<crate::stagex_tcc_selfhost::InventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub musl_native_runtime: Option<crate::stagex_musl_native::InventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub m4_sources: Option<crate::stagex_m4::M4SourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub m4_runtime: Option<crate::stagex_m4::M4InventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diffutils_sources: Option<crate::stagex_diffutils::DiffutilsSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diffutils_runtime: Option<crate::stagex_diffutils::DiffutilsInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grep_sources: Option<crate::stagex_grep::GrepSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grep_runtime: Option<crate::stagex_grep::GrepInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gawk_sources: Option<crate::stagex_gawk::GawkSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gawk_runtime: Option<crate::stagex_gawk::GawkInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bison_sources: Option<crate::stagex_bison::BisonSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bison_runtime: Option<crate::stagex_bison::BisonInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flex_sources: Option<crate::stagex_flex::FlexSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flex_runtime: Option<crate::stagex_flex::FlexInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_full_runtime: Option<crate::stagex_bash_full::BashFullInventoryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binutils_sources: Option<crate::stagex_binutils::BinutilsSourceMaterializationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binutils_runtime: Option<crate::stagex_binutils::BinutilsInventoryReport>,
    pub fallback_events: Vec<String>,
    pub promotions: Vec<OutputPromotionRecord>,
    pub protected_exec_events: Vec<ProtectedSeccompAuditEvent>,
}

#[derive(Debug)]
pub(crate) enum StagexTransitionError {
    Io {
        action: String,
        source: io::Error,
    },
    InvalidInput(String),
    DigestMismatch {
        role: String,
        expected: String,
        actual: String,
    },
    SizeLimit {
        role: String,
        actual_bytes: u64,
        limit_bytes: u64,
    },
    Plan(Vec<String>),
    ProtectedExec(String),
    ProcessSpawn {
        executable: PathBuf,
        source: io::Error,
    },
    ProcessFailure {
        executable: PathBuf,
        exit_code: Option<i32>,
        stderr: String,
    },
    ProcessTimeout {
        executable: PathBuf,
        timeout_ms: u64,
    },
    Audit(String),
}

impl std::fmt::Display for StagexTransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { action, source } => write!(f, "{action}: {source}"),
            Self::InvalidInput(message) => write!(f, "invalid StageX transition input: {message}"),
            Self::DigestMismatch { role, expected, actual } => {
                write!(f, "StageX {role} BLAKE3 mismatch: expected {expected}, got {actual}")
            }
            Self::SizeLimit {
                role,
                actual_bytes,
                limit_bytes,
            } => write!(f, "StageX {role} has {actual_bytes} bytes; limit is {limit_bytes}"),
            Self::Plan(errors) => write!(f, "invalid StageX transition plan: {}", errors.join("; ")),
            Self::ProtectedExec(message) => write!(f, "StageX protected execution failed: {message}"),
            Self::ProcessSpawn { executable, source } => {
                write!(f, "spawning StageX executable {}: {source}", executable.display())
            }
            Self::ProcessFailure {
                executable,
                exit_code,
                stderr,
            } => write!(f, "StageX executable {} failed with status {:?}: {}", executable.display(), exit_code, stderr),
            Self::ProcessTimeout { executable, timeout_ms } => {
                write!(f, "StageX executable {} exceeded {timeout_ms} ms", executable.display())
            }
            Self::Audit(message) => write!(f, "invalid StageX protected-exec audit: {message}"),
        }
    }
}

impl std::error::Error for StagexTransitionError {}

#[derive(Debug)]
struct TransitionManifestAuthority {
    digest_blake3: String,
    source_bundle_manifest_blake3: String,
}

struct StagedTransitionPaths {
    seed: PathBuf,
    hex0_source: PathBuf,
    kaem_source: PathBuf,
    reproduced_hex0: PathBuf,
    kaem: PathBuf,
    kaem_smoke_script: PathBuf,
    kaem_smoke: PathBuf,
}

struct BinutilsStagePaths {
    runtime: PathBuf,
    bash: PathBuf,
    tcc: PathBuf,
    musl_root: PathBuf,
    coreutils_bin: PathBuf,
    sed: PathBuf,
    grep: PathBuf,
    diff: PathBuf,
    cmp: PathBuf,
    gawk: PathBuf,
    m4: PathBuf,
    bison: PathBuf,
    flex: PathBuf,
    make: PathBuf,
}

impl BinutilsStagePaths {
    fn from_transition_root(root: &Path) -> Self {
        let path = |relative: &str| root.join(relative);
        let paths = Self {
            runtime: path("binutils-stage/runtime"),
            bash: path("bash-full-stage/runtime/output/bin/bash-full"),
            tcc: path("tcc-musl-v2-stage/runtime/output/bin/tcc-0.9.27-musl-v2"),
            musl_root: path("musl-native-stage/runtime/output"),
            coreutils_bin: path("coreutils-stage/runtime/output/bin"),
            sed: path("sed-stage/runtime/output/bin/sed"),
            grep: path("grep-stage/runtime/output/bin/grep"),
            diff: path("diffutils-stage/runtime/output/bin/diff"),
            cmp: path("diffutils-stage/runtime/output/bin/cmp"),
            gawk: path("gawk-stage/runtime/output/bin/gawk"),
            m4: path("m4-stage/runtime/output/bin/m4"),
            bison: path("bison-stage/runtime/output/bin/bison"),
            flex: path("flex-stage/runtime/output/bin/flex"),
            make: path("make-stage/runtime/output/bin/make"),
        };
        assert!(paths.runtime.is_absolute());
        assert!(paths.make.is_absolute());
        paths
    }

    fn probe_request<'a>(&'a self, source_root: &'a Path) -> crate::stagex_binutils::BinutilsConfigureProbeRequest<'a> {
        crate::stagex_binutils::BinutilsConfigureProbeRequest {
            source_root,
            scratch_dir: &self.runtime,
            bash: &self.bash,
            tcc: &self.tcc,
            musl_root: &self.musl_root,
            coreutils_bin: &self.coreutils_bin,
            sed: &self.sed,
            grep: &self.grep,
            diff: &self.diff,
            cmp: &self.cmp,
            gawk: &self.gawk,
            m4: &self.m4,
            bison: &self.bison,
            flex: &self.flex,
            make: &self.make,
        }
    }
}

struct BoundedCommandRequest<'a> {
    executable: &'a Path,
    args: &'a [PathBuf],
    current_dir: &'a Path,
    stderr_path: &'a Path,
    retry_generated_etxtbsy: bool,
}

struct ExpectedAuditEvent<'a> {
    executable_path: &'a Path,
    digest_blake3: &'a str,
    inventory_entry_id: String,
}

struct PreparedTransitionContext {
    manifest_authority: TransitionManifestAuthority,
    staged: StagedTransitionPaths,
    source_state_digest_blake3: String,
    plan: StagexMaterializationPlan,
    stage0_root: PathBuf,
    supervisor: ProtectedSeccompSupervisor,
}

struct SeedTransitionArtifacts {
    hex0_promotion: OutputPromotionRecord,
    kaem_promotion: OutputPromotionRecord,
}

#[derive(Clone, Copy)]
struct StageDirSpec<'a> {
    dir_name: &'a str,
    create_action: &'a str,
}

struct PlannedExecutableSpec<'a> {
    authorization_id: &'a str,
    source_stage_id: &'a str,
    path: PathBuf,
    digest_hex: &'a str,
}

#[derive(Clone, Copy)]
struct TransitionStageContext<'a> {
    request: &'a StagexTransitionRequest<'a>,
    manifest_authority: &'a TransitionManifestAuthority,
    supervisor: &'a ProtectedSeccompSupervisor,
    stage0_root: &'a Path,
    source_bundle_path: &'a Path,
}

struct Stage0AndMesArtifacts {
    stage0_full: crate::stagex_stage0_full::Stage0FullInventoryReport,
    mes_m2: crate::stagex_mes::MesM2InventoryReport,
    mes_runtime: crate::stagex_mes_lib::MesRuntimeInventoryReport,
}

struct EarlyToolchainArtifacts {
    tinycc_sources: crate::stagex_tinycc::TinyccSourceMaterializationReport,
    tinycc_runtime: crate::stagex_tinycc::TccMesInventoryReport,
    tinycc27_sources: crate::stagex_tinycc27::Tinycc27SourceMaterializationReport,
    tinycc27_runtime: crate::stagex_tinycc27::Tinycc27InventoryReport,
    make_sources: crate::stagex_make::MakeSourceMaterializationReport,
    make_runtime: crate::stagex_make::MakeInventoryReport,
    gnu_patch_sources: crate::stagex_gnu_patch::GnuPatchSourceMaterializationReport,
    gnu_patch_runtime: crate::stagex_gnu_patch::GnuPatchInventoryReport,
}

struct ArchiveToolsArtifacts {
    gzip_sources: crate::stagex_gzip::GzipSourceMaterializationReport,
    gzip_runtime: crate::stagex_gzip::GzipInventoryReport,
    tar_sources: crate::stagex_tar::TarSourceMaterializationReport,
    tar_runtime: crate::stagex_tar::TarInventoryReport,
    sed_sources: crate::stagex_sed::SedSourceMaterializationReport,
    sed_runtime: crate::stagex_sed::SedInventoryReport,
    bzip2_sources: crate::stagex_bzip2::Bzip2SourceMaterializationReport,
    bzip2_runtime: crate::stagex_bzip2::Bzip2InventoryReport,
}

struct EarlyShellToolsArtifacts {
    coreutils_sources: crate::stagex_coreutils::CoreutilsSourceMaterializationReport,
    coreutils_runtime: crate::stagex_coreutils::CoreutilsInventoryReport,
    oyacc_sources: crate::stagex_oyacc::OyaccSourceMaterializationReport,
    oyacc_runtime: crate::stagex_oyacc::OyaccInventoryReport,
    bash_sources: crate::stagex_bash::BashSourceMaterializationReport,
    bash_runtime: crate::stagex_bash::BashInventoryReport,
}

struct MuslBootstrapArtifacts {
    tcc_musl_prep_runtime: crate::stagex_tcc_musl_prep::TccMuslPrepInventoryReport,
    musl_sources: crate::stagex_musl::MuslSourceMaterializationReport,
    musl_runtime: crate::stagex_musl::MuslInventoryReport,
    tcc_musl_runtime: crate::stagex_tcc_musl::TccMuslInventoryReport,
    musl_pass2_runtime: crate::stagex_musl::MuslInventoryReport,
}

struct TccSelfhostArtifacts {
    tcc_musl_v2_runtime: crate::stagex_tcc_musl_v2::InventoryReport,
    tcc_selfhost_runtime: crate::stagex_tcc_selfhost::InventoryReport,
    musl_native_runtime: crate::stagex_musl_native::InventoryReport,
}

struct GnuTextToolsArtifacts {
    m4_sources: crate::stagex_m4::M4SourceMaterializationReport,
    m4_runtime: crate::stagex_m4::M4InventoryReport,
    diffutils_sources: crate::stagex_diffutils::DiffutilsSourceMaterializationReport,
    diffutils_runtime: crate::stagex_diffutils::DiffutilsInventoryReport,
    grep_sources: crate::stagex_grep::GrepSourceMaterializationReport,
    grep_runtime: crate::stagex_grep::GrepInventoryReport,
    gawk_sources: crate::stagex_gawk::GawkSourceMaterializationReport,
    gawk_runtime: crate::stagex_gawk::GawkInventoryReport,
}

struct GnuParserAndBashArtifacts {
    bison_sources: crate::stagex_bison::BisonSourceMaterializationReport,
    bison_runtime: crate::stagex_bison::BisonInventoryReport,
    flex_sources: crate::stagex_flex::FlexSourceMaterializationReport,
    flex_runtime: crate::stagex_flex::FlexInventoryReport,
    bash_full_runtime: crate::stagex_bash_full::BashFullInventoryReport,
}

struct BinutilsArtifacts {
    binutils_sources: crate::stagex_binutils::BinutilsSourceMaterializationReport,
    binutils_runtime: crate::stagex_binutils::BinutilsInventoryReport,
}

struct FullSourceTransitionArtifacts {
    stage0_and_mes: Stage0AndMesArtifacts,
    early_toolchain: EarlyToolchainArtifacts,
    archive_tools: ArchiveToolsArtifacts,
    early_shell_tools: EarlyShellToolsArtifacts,
    musl_bootstrap: MuslBootstrapArtifacts,
    tcc_selfhost: TccSelfhostArtifacts,
    gnu_text_tools: GnuTextToolsArtifacts,
    gnu_parser_and_bash: GnuParserAndBashArtifacts,
    binutils: BinutilsArtifacts,
}

struct CompletedTransitionExecution {
    seed_artifacts: SeedTransitionArtifacts,
    full_artifacts: Option<FullSourceTransitionArtifacts>,
    binutils_event_count: Option<usize>,
    protected_exec_events: Vec<ProtectedSeccompAuditEvent>,
}

struct TransitionReportBase {
    plan_digest_blake3: String,
    source_state_digest_blake3: String,
    kaem_smoke_digest_blake3: String,
    promotions: Vec<OutputPromotionRecord>,
    protected_exec_events: Vec<ProtectedSeccompAuditEvent>,
}

pub(crate) fn materialize_protected_transition(
    request: StagexTransitionRequest<'_>,
) -> Result<StagexTransitionReport, StagexTransitionError> {
    debug_assert!(!request.scratch_dir.as_os_str().is_empty());
    let prepared = prepare_transition_context(&request)?;
    let seed_artifacts = execute_seed_bootstrap_stages(&prepared.staged, &prepared.supervisor)?;
    let completed = execute_protected_source_phases(&request, &prepared, seed_artifacts)?;
    let report = finalize_protected_transition(&request, prepared, completed)?;
    debug_assert_eq!(report.status, "complete");
    Ok(report)
}

fn prepare_transition_context(
    request: &StagexTransitionRequest<'_>,
) -> Result<PreparedTransitionContext, StagexTransitionError> {
    debug_assert!(!request.lineage_manifest_path.as_os_str().is_empty());
    let manifest_authority = load_transition_manifest_authority(request.lineage_manifest_path)?;
    let staged = stage_transition_inputs(request)?;
    validate_stage0_optional_inputs(request.source_bundle_path, request.stage0_answers_path)?;
    validate_optional_source_bundle(request.source_bundle_path, &manifest_authority)?;
    let source_state_digest_blake3 = source_state_digest(
        &staged,
        request.source_bundle_path.map(|_| manifest_authority.source_bundle_manifest_blake3.as_str()),
    )?;
    let plan = build_transition_plan(
        &manifest_authority,
        &staged,
        &source_state_digest_blake3,
        request.source_bundle_path.is_some(),
    )?;
    write_json_create_new(&request.scratch_dir.join(PLAN_FILE_NAME), &plan)?;
    let promotion_stage_ids = promotion_stage_ids(&plan);
    let stage0_root = request.scratch_dir.join("stage0-mini");
    let planned_executables =
        planned_transition_executables(request.scratch_dir, request.source_bundle_path.is_some())?;
    let policy = ProtectedExecPolicy::from_stagex_plan(
        staged.seed.clone(),
        HEX0_SEED_BLAKE3.to_string(),
        &promotion_stage_ids,
        &planned_executables,
    )
    .map_err(|error| StagexTransitionError::ProtectedExec(error.to_string()))?;
    let supervisor = install_current_thread_exec_supervisor(policy)
        .map_err(|error| StagexTransitionError::ProtectedExec(error.to_string()))?;
    debug_assert!(!source_state_digest_blake3.is_empty());
    Ok(PreparedTransitionContext {
        manifest_authority,
        staged,
        source_state_digest_blake3,
        plan,
        stage0_root,
        supervisor,
    })
}

fn execute_seed_bootstrap_stages(
    staged: &StagedTransitionPaths,
    supervisor: &ProtectedSeccompSupervisor,
) -> Result<SeedTransitionArtifacts, StagexTransitionError> {
    debug_assert!(staged.seed.is_file());
    run_hex0_reproduction(staged)?;
    let hex0_promotion =
        promote_executable(supervisor, HEX0_REPRODUCTION_STAGE_ID, &staged.reproduced_hex0, HEX0_SEED_BLAKE3)?;
    run_kaem_materialization(staged)?;
    let kaem_promotion =
        promote_executable(supervisor, KAEM_MATERIALIZATION_STAGE_ID, &staged.kaem, KAEM_OUTPUT_BLAKE3)?;
    run_kaem_smoke(staged)?;
    debug_assert!(staged.kaem_smoke.is_file());
    Ok(SeedTransitionArtifacts {
        hex0_promotion,
        kaem_promotion,
    })
}

fn run_stage_with_failure_audit<T, E: std::fmt::Display>(
    scratch_dir: &Path,
    supervisor: &ProtectedSeccompSupervisor,
    stage_operation: impl FnOnce() -> Result<T, E>,
) -> Result<T, StagexTransitionError> {
    debug_assert!(!scratch_dir.as_os_str().is_empty());
    debug_assert!(scratch_dir.is_dir());
    match stage_operation() {
        Ok(report) => Ok(report),
        Err(error) => {
            thread::sleep(Duration::from_millis(AUDIT_FLUSH_WAIT_MS));
            let events = supervisor.audit_events();
            write_protected_exec_audit(&scratch_dir.join(FAILURE_AUDIT_FILE_NAME), &events)?;
            Err(StagexTransitionError::ProtectedExec(error.to_string()))
        }
    }
}

fn run_authenticated_source_stage<S, R, E1: std::fmt::Display, E2: std::fmt::Display>(
    ctx: &TransitionStageContext<'_>,
    dir_spec: StageDirSpec<'_>,
    materialize_sources: impl FnOnce(&Path, &str, &Path) -> Result<S, E1>,
    derive_inventory: impl FnOnce(&S, &Path) -> Result<R, E2>,
) -> Result<(S, R), StagexTransitionError> {
    debug_assert!(!dir_spec.dir_name.is_empty());
    debug_assert!(!dir_spec.create_action.is_empty());
    let stage = ctx.request.scratch_dir.join(dir_spec.dir_name);
    fs::create_dir(&stage).map_err(|source| io_error(dir_spec.create_action, source))?;
    let sources = materialize_sources(
        ctx.source_bundle_path,
        &ctx.manifest_authority.source_bundle_manifest_blake3,
        &stage.join("sources"),
    )
    .map_err(|error| StagexTransitionError::ProtectedExec(error.to_string()))?;
    let report = run_stage_with_failure_audit(ctx.request.scratch_dir, ctx.supervisor, || {
        derive_inventory(&sources, &stage.join("runtime"))
    })?;
    Ok((sources, report))
}

fn run_derived_stage<R, E: std::fmt::Display>(
    ctx: &TransitionStageContext<'_>,
    dir_spec: StageDirSpec<'_>,
    derive_inventory: impl FnOnce(&Path) -> Result<R, E>,
) -> Result<R, StagexTransitionError> {
    debug_assert!(!dir_spec.dir_name.is_empty());
    debug_assert!(!dir_spec.create_action.is_empty());
    let stage = ctx.request.scratch_dir.join(dir_spec.dir_name);
    fs::create_dir(&stage).map_err(|source| io_error(dir_spec.create_action, source))?;
    run_stage_with_failure_audit(ctx.request.scratch_dir, ctx.supervisor, || derive_inventory(&stage.join("runtime")))
}

struct PreBinutilsArtifacts {
    stage0_and_mes: Stage0AndMesArtifacts,
    early_toolchain: EarlyToolchainArtifacts,
    archive_tools: ArchiveToolsArtifacts,
    early_shell_tools: EarlyShellToolsArtifacts,
    musl_bootstrap: MuslBootstrapArtifacts,
    tcc_selfhost: TccSelfhostArtifacts,
    gnu_text_tools: GnuTextToolsArtifacts,
    gnu_parser_and_bash: GnuParserAndBashArtifacts,
}

fn execute_protected_source_phases(
    request: &StagexTransitionRequest<'_>,
    prepared: &PreparedTransitionContext,
    seed_artifacts: SeedTransitionArtifacts,
) -> Result<CompletedTransitionExecution, StagexTransitionError> {
    debug_assert!(request.source_bundle_path.is_some() == request.stage0_answers_path.is_some());
    debug_assert!(request.scratch_dir.is_dir());
    let stage_ctx = match (request.source_bundle_path, request.stage0_answers_path) {
        (Some(source_bundle_path), Some(answers_path)) => Some((
            TransitionStageContext {
                request,
                manifest_authority: &prepared.manifest_authority,
                supervisor: &prepared.supervisor,
                stage0_root: &prepared.stage0_root,
                source_bundle_path,
            },
            answers_path,
        )),
        _ => None,
    };
    let pre_binutils = match stage_ctx {
        Some((ctx, answers_path)) => Some(run_pre_binutils_source_phases(&ctx, &prepared.staged, answers_path)?),
        None => None,
    };
    let binutils_ctx = stage_ctx.as_ref().map(|(ctx, _)| ctx);
    let binutils_outcome = run_binutils_quiescent_bracket(&prepared.supervisor, binutils_ctx)?;
    let full_artifacts = match (pre_binutils, binutils_outcome.binutils) {
        (Some(pre), Some(binutils)) => Some(FullSourceTransitionArtifacts {
            stage0_and_mes: pre.stage0_and_mes,
            early_toolchain: pre.early_toolchain,
            archive_tools: pre.archive_tools,
            early_shell_tools: pre.early_shell_tools,
            musl_bootstrap: pre.musl_bootstrap,
            tcc_selfhost: pre.tcc_selfhost,
            gnu_text_tools: pre.gnu_text_tools,
            gnu_parser_and_bash: pre.gnu_parser_and_bash,
            binutils,
        }),
        _ => None,
    };
    Ok(CompletedTransitionExecution {
        seed_artifacts,
        full_artifacts,
        binutils_event_count: binutils_outcome.event_count,
        protected_exec_events: binutils_outcome.protected_exec_events,
    })
}

fn run_pre_binutils_source_phases(
    ctx: &TransitionStageContext<'_>,
    staged: &StagedTransitionPaths,
    answers_path: &Path,
) -> Result<PreBinutilsArtifacts, StagexTransitionError> {
    debug_assert!(ctx.request.scratch_dir.is_dir());
    debug_assert!(answers_path.is_file());
    let stage0_and_mes = run_stage0_and_mes_phases(ctx, staged, answers_path)?;
    let early_toolchain = run_early_toolchain_phases(ctx)?;
    let archive_tools = run_archive_tools_phases(ctx)?;
    let early_shell_tools = run_early_shell_tools_phases(ctx)?;
    let musl_bootstrap = run_musl_bootstrap_phases(ctx, &early_toolchain)?;
    let tcc_selfhost = run_tcc_selfhost_phases(ctx, &early_toolchain, &musl_bootstrap)?;
    let gnu_text_tools = run_gnu_text_tools_phases(ctx)?;
    let gnu_parser_and_bash = run_gnu_parser_and_bash_phases(ctx)?;
    Ok(PreBinutilsArtifacts {
        stage0_and_mes,
        early_toolchain,
        archive_tools,
        early_shell_tools,
        musl_bootstrap,
        tcc_selfhost,
        gnu_text_tools,
        gnu_parser_and_bash,
    })
}

struct BinutilsQuiescentOutcome {
    binutils: Option<BinutilsArtifacts>,
    event_count: Option<usize>,
    protected_exec_events: Vec<ProtectedSeccompAuditEvent>,
}

fn run_binutils_quiescent_bracket(
    supervisor: &ProtectedSeccompSupervisor,
    ctx: Option<&TransitionStageContext<'_>>,
) -> Result<BinutilsQuiescentOutcome, StagexTransitionError> {
    debug_assert!(ctx.is_none_or(|c| c.request.scratch_dir.is_dir()));
    crate::protected_exec_seccomp::reap_adopted_exec_descendants()
        .map_err(|error| StagexTransitionError::ProtectedExec(error.to_string()))?;
    let binutils_event_start = supervisor
        .wait_for_audit_quiescence()
        .map_err(|error| StagexTransitionError::ProtectedExec(error.to_string()))?;
    let binutils = match ctx {
        Some(ctx) => Some(run_binutils_stage(ctx)?),
        None => None,
    };
    crate::protected_exec_seccomp::reap_adopted_exec_descendants()
        .map_err(|error| StagexTransitionError::ProtectedExec(error.to_string()))?;
    let quiescent_event_count = supervisor
        .wait_for_audit_quiescence()
        .map_err(|error| StagexTransitionError::ProtectedExec(error.to_string()))?;
    let protected_exec_events = supervisor.audit_events();
    let event_count = if binutils.is_some() {
        Some(
            quiescent_event_count
                .checked_sub(binutils_event_start)
                .ok_or_else(|| StagexTransitionError::Audit("binutils audit end precedes start".to_string()))?,
        )
    } else {
        None
    };
    if protected_exec_events.len() != quiescent_event_count {
        return Err(StagexTransitionError::Audit("protected exec audit changed after quiescence".to_string()));
    }
    debug_assert_eq!(protected_exec_events.len(), quiescent_event_count);
    Ok(BinutilsQuiescentOutcome {
        binutils,
        event_count,
        protected_exec_events,
    })
}

fn run_stage0_and_mes_phases(
    ctx: &TransitionStageContext<'_>,
    staged: &StagedTransitionPaths,
    answers_path: &Path,
) -> Result<Stage0AndMesArtifacts, StagexTransitionError> {
    debug_assert!(staged.reproduced_hex0.is_file());
    debug_assert!(answers_path.is_file());
    let mini = crate::stagex_stage0::derive_protected_stage0_mini_inventory(
        crate::stagex_stage0::Stage0MiniInventoryRequest {
            source_bundle_path: ctx.source_bundle_path,
            expected_source_bundle_blake3: &ctx.manifest_authority.source_bundle_manifest_blake3,
            reproduced_hex0_path: &staged.reproduced_hex0,
            kaem_path: &staged.kaem,
            scratch_dir: ctx.stage0_root,
        },
        ctx.supervisor,
    )
    .map_err(|error| StagexTransitionError::ProtectedExec(error.to_string()))?;
    let stage0_full =
        crate::stagex_stage0_full::derive_protected_stage0_full_inventory(mini, answers_path, ctx.supervisor)
            .map_err(|error| StagexTransitionError::ProtectedExec(error.to_string()))?;
    let mes_stage_root = ctx.request.scratch_dir.join("mes-stage");
    let mes_m2 = run_stage_with_failure_audit(ctx.request.scratch_dir, ctx.supervisor, || {
        crate::stagex_mes::derive_mes_m2_inventory(crate::stagex_mes::MesM2InventoryRequest {
            source_bundle_path: ctx.source_bundle_path,
            expected_source_bundle_blake3: &ctx.manifest_authority.source_bundle_manifest_blake3,
            full_stage0_root: ctx.stage0_root,
            scratch_dir: &mes_stage_root,
            protected_exec_enforced: true,
        })
    })?;
    let mes_runtime = run_stage_with_failure_audit(ctx.request.scratch_dir, ctx.supervisor, || {
        crate::stagex_mes_lib::derive_mes_runtime_inventory(crate::stagex_mes_lib::MesRuntimeInventoryRequest {
            mes_source_root: &mes_stage_root.join("mes-0.27.1"),
            nyacc_source_root: &mes_stage_root.join("nyacc"),
            stage0_root: ctx.stage0_root,
            output_root: &mes_stage_root.join("mes-runtime"),
            protected_exec_enforced: true,
        })
    })?;
    Ok(Stage0AndMesArtifacts {
        stage0_full,
        mes_m2,
        mes_runtime,
    })
}

fn run_early_toolchain_phases(
    ctx: &TransitionStageContext<'_>,
) -> Result<EarlyToolchainArtifacts, StagexTransitionError> {
    debug_assert!(ctx.request.scratch_dir.is_dir());
    debug_assert!(ctx.stage0_root.is_dir());
    let (tinycc_sources, tinycc_runtime, tinycc27_sources, tinycc27_runtime) = run_tinycc_phases(ctx)?;
    let (make_sources, make_runtime, gnu_patch_sources, gnu_patch_runtime) = run_make_and_patch_phases(ctx)?;
    Ok(EarlyToolchainArtifacts {
        tinycc_sources,
        tinycc_runtime,
        tinycc27_sources,
        tinycc27_runtime,
        make_sources,
        make_runtime,
        gnu_patch_sources,
        gnu_patch_runtime,
    })
}

fn run_tinycc_phases(
    ctx: &TransitionStageContext<'_>,
) -> Result<
    (
        crate::stagex_tinycc::TinyccSourceMaterializationReport,
        crate::stagex_tinycc::TccMesInventoryReport,
        crate::stagex_tinycc27::Tinycc27SourceMaterializationReport,
        crate::stagex_tinycc27::Tinycc27InventoryReport,
    ),
    StagexTransitionError,
> {
    debug_assert!(ctx.request.scratch_dir.is_dir());
    debug_assert!(ctx.stage0_root.is_dir());
    let (tinycc_sources, tinycc_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "tinycc-stage",
            create_action: "creating create-new protected TinyCC stage root",
        },
        crate::stagex_tinycc::materialize_authenticated_tinycc_source,
        |sources, runtime_dir| {
            crate::stagex_tinycc::derive_tcc_mes_inventory(crate::stagex_tinycc::TccMesInventoryRequest {
                tinycc_source_root: &sources.output_path,
                mes_source_root: &sources.mes_output_path,
                mes_runtime_root: &ctx.request.scratch_dir.join("mes-stage/mes-runtime"),
                mes_m2_path: &ctx.request.scratch_dir.join("mes-stage/mes-0.27.1/bin/mes-m2"),
                stage0_root: ctx.stage0_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let (tinycc27_sources, tinycc27_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "tinycc27-stage",
            create_action: "creating create-new protected TinyCC 0.9.27 stage root",
        },
        crate::stagex_tinycc27::materialize_authenticated_tinycc27_source,
        |sources, runtime_dir| {
            crate::stagex_tinycc27::derive_tinycc27_inventory(crate::stagex_tinycc27::Tinycc27InventoryRequest {
                source_root: &sources.output_path,
                mes_source_root: &tinycc_sources.mes_output_path,
                tinycc26_root: &ctx.request.scratch_dir.join("tinycc-stage/runtime/output"),
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok((tinycc_sources, tinycc_runtime, tinycc27_sources, tinycc27_runtime))
}

fn run_make_and_patch_phases(
    ctx: &TransitionStageContext<'_>,
) -> Result<
    (
        crate::stagex_make::MakeSourceMaterializationReport,
        crate::stagex_make::MakeInventoryReport,
        crate::stagex_gnu_patch::GnuPatchSourceMaterializationReport,
        crate::stagex_gnu_patch::GnuPatchInventoryReport,
    ),
    StagexTransitionError,
> {
    debug_assert!(ctx.request.scratch_dir.is_dir());
    debug_assert!(ctx.request.scratch_dir.join("tinycc27-stage/runtime/output").is_dir());
    let tinycc27_root = ctx.request.scratch_dir.join("tinycc27-stage/runtime/output");
    let (make_sources, make_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "make-stage",
            create_action: "creating create-new protected GNU Make stage root",
        },
        crate::stagex_make::materialize_authenticated_make_source,
        |sources, runtime_dir| {
            crate::stagex_make::derive_make_inventory(crate::stagex_make::MakeInventoryRequest {
                source_root: &sources.output_path,
                tinycc27_root: &tinycc27_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let (gnu_patch_sources, gnu_patch_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "gnu-patch-stage",
            create_action: "creating create-new protected GNU patch stage root",
        },
        crate::stagex_gnu_patch::materialize_authenticated_gnu_patch_source,
        |sources, runtime_dir| {
            crate::stagex_gnu_patch::derive_gnu_patch_inventory(crate::stagex_gnu_patch::GnuPatchInventoryRequest {
                source_root: &sources.output_path,
                tinycc27_root: &tinycc27_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok((make_sources, make_runtime, gnu_patch_sources, gnu_patch_runtime))
}

fn run_archive_tools_phases(ctx: &TransitionStageContext<'_>) -> Result<ArchiveToolsArtifacts, StagexTransitionError> {
    debug_assert!(ctx.request.scratch_dir.is_dir());
    debug_assert!(ctx.request.scratch_dir.join("tinycc27-stage/runtime/output").is_dir());
    let (gzip_sources, gzip_runtime, tar_sources, tar_runtime) = run_gzip_and_tar_phases(ctx)?;
    let (sed_sources, sed_runtime, bzip2_sources, bzip2_runtime) = run_sed_and_bzip2_phases(ctx)?;
    Ok(ArchiveToolsArtifacts {
        gzip_sources,
        gzip_runtime,
        tar_sources,
        tar_runtime,
        sed_sources,
        sed_runtime,
        bzip2_sources,
        bzip2_runtime,
    })
}

fn run_gzip_and_tar_phases(
    ctx: &TransitionStageContext<'_>,
) -> Result<
    (
        crate::stagex_gzip::GzipSourceMaterializationReport,
        crate::stagex_gzip::GzipInventoryReport,
        crate::stagex_tar::TarSourceMaterializationReport,
        crate::stagex_tar::TarInventoryReport,
    ),
    StagexTransitionError,
> {
    debug_assert!(ctx.request.scratch_dir.is_dir());
    debug_assert!(ctx.request.scratch_dir.join("tinycc27-stage/runtime/output").is_dir());
    let tinycc27_root = ctx.request.scratch_dir.join("tinycc27-stage/runtime/output");
    let (gzip_sources, gzip_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "gzip-stage",
            create_action: "creating create-new protected gzip stage root",
        },
        crate::stagex_gzip::materialize_authenticated_gzip_source,
        |sources, runtime_dir| {
            crate::stagex_gzip::derive_gzip_inventory(crate::stagex_gzip::GzipInventoryRequest {
                source_root: &sources.output_path,
                tinycc27_root: &tinycc27_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let (tar_sources, tar_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "tar-stage",
            create_action: "creating create-new protected GNU tar stage root",
        },
        crate::stagex_tar::materialize_authenticated_tar_source,
        |sources, runtime_dir| {
            crate::stagex_tar::derive_tar_inventory(crate::stagex_tar::TarInventoryRequest {
                source_root: &sources.output_path,
                tinycc27_root: &tinycc27_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok((gzip_sources, gzip_runtime, tar_sources, tar_runtime))
}

fn run_sed_and_bzip2_phases(
    ctx: &TransitionStageContext<'_>,
) -> Result<
    (
        crate::stagex_sed::SedSourceMaterializationReport,
        crate::stagex_sed::SedInventoryReport,
        crate::stagex_bzip2::Bzip2SourceMaterializationReport,
        crate::stagex_bzip2::Bzip2InventoryReport,
    ),
    StagexTransitionError,
> {
    debug_assert!(ctx.request.scratch_dir.is_dir());
    debug_assert!(ctx.request.scratch_dir.join("tinycc27-stage/runtime/output").is_dir());
    let tinycc27_root = ctx.request.scratch_dir.join("tinycc27-stage/runtime/output");
    let (sed_sources, sed_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "sed-stage",
            create_action: "creating create-new protected GNU sed stage root",
        },
        crate::stagex_sed::materialize_authenticated_sed_source,
        |sources, runtime_dir| {
            crate::stagex_sed::derive_sed_inventory(crate::stagex_sed::SedInventoryRequest {
                source_root: &sources.output_path,
                tinycc27_root: &tinycc27_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let (bzip2_sources, bzip2_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "bzip2-stage",
            create_action: "creating create-new protected bzip2 stage root",
        },
        crate::stagex_bzip2::materialize_authenticated_bzip2_source,
        |sources, runtime_dir| {
            crate::stagex_bzip2::derive_bzip2_inventory(crate::stagex_bzip2::Bzip2InventoryRequest {
                source_root: &sources.output_path,
                tinycc27_root: &tinycc27_root,
                sed_root: &ctx.request.scratch_dir.join("sed-stage/runtime/output"),
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok((sed_sources, sed_runtime, bzip2_sources, bzip2_runtime))
}

fn run_early_shell_tools_phases(
    ctx: &TransitionStageContext<'_>,
) -> Result<EarlyShellToolsArtifacts, StagexTransitionError> {
    debug_assert!(ctx.request.scratch_dir.is_dir());
    debug_assert!(ctx.request.scratch_dir.join("gnu-patch-stage/runtime/output").is_dir());
    let tinycc27_root = ctx.request.scratch_dir.join("tinycc27-stage/runtime/output");
    let patch_root = ctx.request.scratch_dir.join("gnu-patch-stage/runtime/output");
    let (coreutils_sources, coreutils_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "coreutils-stage",
            create_action: "creating create-new protected coreutils stage root",
        },
        crate::stagex_coreutils::materialize_authenticated_coreutils_source,
        |sources, runtime_dir| {
            crate::stagex_coreutils::derive_coreutils_inventory(crate::stagex_coreutils::CoreutilsInventoryRequest {
                source_root: &sources.output_path,
                tinycc27_root: &tinycc27_root,
                patch_root: &patch_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let (oyacc_sources, oyacc_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "oyacc-stage",
            create_action: "creating create-new protected oyacc stage root",
        },
        crate::stagex_oyacc::materialize_authenticated_oyacc_source,
        |sources, runtime_dir| {
            crate::stagex_oyacc::derive_oyacc_inventory(crate::stagex_oyacc::OyaccInventoryRequest {
                source_root: &sources.output_path,
                tinycc27_root: &tinycc27_root,
                patch_root: &patch_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let (bash_sources, bash_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "bash-stage",
            create_action: "creating create-new protected bash stage root",
        },
        crate::stagex_bash::materialize_authenticated_bash_source,
        |sources, runtime_dir| {
            crate::stagex_bash::derive_bash_inventory(crate::stagex_bash::BashInventoryRequest {
                source_root: &sources.output_path,
                tinycc27_root: &tinycc27_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok(EarlyShellToolsArtifacts {
        coreutils_sources,
        coreutils_runtime,
        oyacc_sources,
        oyacc_runtime,
        bash_sources,
        bash_runtime,
    })
}

fn run_musl_bootstrap_phases(
    ctx: &TransitionStageContext<'_>,
    early_toolchain: &EarlyToolchainArtifacts,
) -> Result<MuslBootstrapArtifacts, StagexTransitionError> {
    debug_assert!(early_toolchain.tinycc27_sources.output_path.is_dir());
    debug_assert!(ctx.request.scratch_dir.is_dir());
    let (tcc_musl_prep_runtime, musl_sources, musl_runtime) =
        run_tcc_musl_prep_and_musl1_phases(ctx, &early_toolchain.tinycc27_sources.output_path)?;
    let (tcc_musl_runtime, musl_pass2_runtime) =
        run_tcc_musl_and_musl2_phases(ctx, &early_toolchain.tinycc27_sources.output_path, &musl_sources.output_path)?;
    Ok(MuslBootstrapArtifacts {
        tcc_musl_prep_runtime,
        musl_sources,
        musl_runtime,
        tcc_musl_runtime,
        musl_pass2_runtime,
    })
}

fn run_tcc_musl_prep_and_musl1_phases(
    ctx: &TransitionStageContext<'_>,
    tinycc27_source_root: &Path,
) -> Result<
    (
        crate::stagex_tcc_musl_prep::TccMuslPrepInventoryReport,
        crate::stagex_musl::MuslSourceMaterializationReport,
        crate::stagex_musl::MuslInventoryReport,
    ),
    StagexTransitionError,
> {
    debug_assert!(tinycc27_source_root.is_dir());
    debug_assert!(ctx.request.scratch_dir.is_dir());
    let tcc_musl_prep_runtime = run_derived_stage(
        ctx,
        StageDirSpec {
            dir_name: "tcc-musl-prep-stage",
            create_action: "creating create-new protected TinyCC musl-prep stage root",
        },
        |runtime_dir| {
            crate::stagex_tcc_musl_prep::derive_tcc_musl_prep_inventory(
                crate::stagex_tcc_musl_prep::TccMuslPrepInventoryRequest {
                    tinycc27_source_root,
                    tinycc27_root: &ctx.request.scratch_dir.join("tinycc27-stage/runtime/output"),
                    scratch_dir: runtime_dir,
                    protected_exec_enforced: true,
                },
            )
        },
    )?;
    let (musl_sources, musl_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "musl-stage",
            create_action: "creating create-new protected musl stage root",
        },
        crate::stagex_musl::materialize_authenticated_musl_source,
        |sources, runtime_dir| {
            crate::stagex_musl::derive_musl_inventory(crate::stagex_musl::MuslInventoryRequest {
                source_root: &sources.output_path,
                compiler_root: &ctx.request.scratch_dir.join("tcc-musl-prep-stage/runtime/output"),
                profile: crate::stagex_musl::MuslProfile::First,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok((tcc_musl_prep_runtime, musl_sources, musl_runtime))
}

fn run_tcc_musl_and_musl2_phases(
    ctx: &TransitionStageContext<'_>,
    tinycc27_source_root: &Path,
    musl_source_root: &Path,
) -> Result<
    (crate::stagex_tcc_musl::TccMuslInventoryReport, crate::stagex_musl::MuslInventoryReport),
    StagexTransitionError,
> {
    debug_assert!(tinycc27_source_root.is_dir());
    debug_assert!(musl_source_root.is_dir());
    let tcc_musl_runtime = run_derived_stage(
        ctx,
        StageDirSpec {
            dir_name: "tcc-musl-stage",
            create_action: "creating create-new protected musl-linked TinyCC stage root",
        },
        |runtime_dir| {
            crate::stagex_tcc_musl::derive_tcc_musl_inventory(crate::stagex_tcc_musl::TccMuslInventoryRequest {
                tinycc27_source_root,
                tcc_musl_prep_root: &ctx.request.scratch_dir.join("tcc-musl-prep-stage/runtime/output"),
                musl_root: &ctx.request.scratch_dir.join("musl-stage/runtime/output"),
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let musl_pass2_runtime = run_derived_stage(
        ctx,
        StageDirSpec {
            dir_name: "musl-pass2-stage",
            create_action: "creating create-new protected second-musl stage root",
        },
        |runtime_dir| {
            crate::stagex_musl::derive_musl_inventory(crate::stagex_musl::MuslInventoryRequest {
                source_root: musl_source_root,
                compiler_root: &ctx.request.scratch_dir.join("tcc-musl-stage/runtime/output"),
                profile: crate::stagex_musl::MuslProfile::Second,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok((tcc_musl_runtime, musl_pass2_runtime))
}

fn run_tcc_selfhost_phases(
    ctx: &TransitionStageContext<'_>,
    early_toolchain: &EarlyToolchainArtifacts,
    musl_bootstrap: &MuslBootstrapArtifacts,
) -> Result<TccSelfhostArtifacts, StagexTransitionError> {
    debug_assert!(early_toolchain.tinycc27_sources.output_path.is_dir());
    debug_assert!(musl_bootstrap.musl_sources.output_path.is_dir());
    let tinycc26_root = ctx.request.scratch_dir.join("tinycc-stage/runtime/output");
    let musl_pass2_root = ctx.request.scratch_dir.join("musl-pass2-stage/runtime/output");
    let tcc_musl_v2_runtime = run_derived_stage(
        ctx,
        StageDirSpec {
            dir_name: "tcc-musl-v2-stage",
            create_action: "creating create-new protected TinyCC musl-v2 stage root",
        },
        |runtime_dir| {
            crate::stagex_tcc_musl_v2::derive_inventory(crate::stagex_tcc_musl_v2::InventoryRequest {
                tinycc27_source_root: &early_toolchain.tinycc27_sources.output_path,
                tinycc26_root: &tinycc26_root,
                tcc_musl_prep_root: &ctx.request.scratch_dir.join("tcc-musl-prep-stage/runtime/output"),
                musl_pass2_root: &musl_pass2_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let tcc_musl_v2_root = ctx.request.scratch_dir.join("tcc-musl-v2-stage/runtime/output");
    let tcc_selfhost_runtime = run_derived_stage(
        ctx,
        StageDirSpec {
            dir_name: "tcc-musl-selfhost-stage",
            create_action: "creating create-new protected TinyCC self-host stage root",
        },
        |runtime_dir| {
            crate::stagex_tcc_selfhost::derive_inventory(crate::stagex_tcc_selfhost::InventoryRequest {
                tcc_musl_v2_root: &tcc_musl_v2_root,
                tinycc26_root: &tinycc26_root,
                musl_pass2_root: &musl_pass2_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let musl_native_runtime = run_derived_stage(
        ctx,
        StageDirSpec {
            dir_name: "musl-native-stage",
            create_action: "creating create-new protected native musl stage root",
        },
        |runtime_dir| {
            crate::stagex_musl_native::derive_inventory(crate::stagex_musl_native::InventoryRequest {
                source_root: &musl_bootstrap.musl_sources.output_path,
                selfhost_root: &ctx.request.scratch_dir.join("tcc-musl-selfhost-stage/runtime/output"),
                predecessor_root: &tcc_musl_v2_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok(TccSelfhostArtifacts {
        tcc_musl_v2_runtime,
        tcc_selfhost_runtime,
        musl_native_runtime,
    })
}

fn run_gnu_text_tools_phases(ctx: &TransitionStageContext<'_>) -> Result<GnuTextToolsArtifacts, StagexTransitionError> {
    debug_assert!(ctx.request.scratch_dir.join("tcc-musl-v2-stage/runtime/output").is_dir());
    debug_assert!(ctx.request.scratch_dir.join("musl-native-stage/runtime/output").is_dir());
    let (m4_sources, m4_runtime, diffutils_sources, diffutils_runtime) = run_m4_and_diffutils_phases(ctx)?;
    let (grep_sources, grep_runtime, gawk_sources, gawk_runtime) = run_grep_and_gawk_phases(ctx)?;
    Ok(GnuTextToolsArtifacts {
        m4_sources,
        m4_runtime,
        diffutils_sources,
        diffutils_runtime,
        grep_sources,
        grep_runtime,
        gawk_sources,
        gawk_runtime,
    })
}

fn run_m4_and_diffutils_phases(
    ctx: &TransitionStageContext<'_>,
) -> Result<
    (
        crate::stagex_m4::M4SourceMaterializationReport,
        crate::stagex_m4::M4InventoryReport,
        crate::stagex_diffutils::DiffutilsSourceMaterializationReport,
        crate::stagex_diffutils::DiffutilsInventoryReport,
    ),
    StagexTransitionError,
> {
    debug_assert!(ctx.request.scratch_dir.join("tcc-musl-v2-stage/runtime/output").is_dir());
    debug_assert!(ctx.request.scratch_dir.join("musl-native-stage/runtime/output").is_dir());
    let tcc_musl_v2_root = ctx.request.scratch_dir.join("tcc-musl-v2-stage/runtime/output");
    let musl_native_root = ctx.request.scratch_dir.join("musl-native-stage/runtime/output");
    let (m4_sources, m4_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "m4-stage",
            create_action: "creating create-new protected GNU M4 stage root",
        },
        crate::stagex_m4::materialize_authenticated_m4_source,
        |sources, runtime_dir| {
            crate::stagex_m4::derive_m4_inventory(crate::stagex_m4::M4InventoryRequest {
                source_root: &sources.output_path,
                tcc_musl_v2_root: &tcc_musl_v2_root,
                musl_native_root: &musl_native_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let (diffutils_sources, diffutils_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "diffutils-stage",
            create_action: "creating create-new protected GNU diffutils stage root",
        },
        crate::stagex_diffutils::materialize_authenticated_diffutils_source,
        |sources, runtime_dir| {
            crate::stagex_diffutils::derive_diffutils_inventory(crate::stagex_diffutils::DiffutilsInventoryRequest {
                source_root: &sources.output_path,
                tcc_musl_v2_root: &tcc_musl_v2_root,
                musl_native_root: &musl_native_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok((m4_sources, m4_runtime, diffutils_sources, diffutils_runtime))
}

fn run_grep_and_gawk_phases(
    ctx: &TransitionStageContext<'_>,
) -> Result<
    (
        crate::stagex_grep::GrepSourceMaterializationReport,
        crate::stagex_grep::GrepInventoryReport,
        crate::stagex_gawk::GawkSourceMaterializationReport,
        crate::stagex_gawk::GawkInventoryReport,
    ),
    StagexTransitionError,
> {
    debug_assert!(ctx.request.scratch_dir.join("tcc-musl-v2-stage/runtime/output").is_dir());
    debug_assert!(ctx.request.scratch_dir.join("musl-native-stage/runtime/output").is_dir());
    let tcc_musl_v2_root = ctx.request.scratch_dir.join("tcc-musl-v2-stage/runtime/output");
    let musl_native_root = ctx.request.scratch_dir.join("musl-native-stage/runtime/output");
    let (grep_sources, grep_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "grep-stage",
            create_action: "creating create-new protected GNU grep stage root",
        },
        crate::stagex_grep::materialize_authenticated_grep_source,
        |sources, runtime_dir| {
            crate::stagex_grep::derive_grep_inventory(crate::stagex_grep::GrepInventoryRequest {
                source_root: &sources.output_path,
                tcc_musl_v2_root: &tcc_musl_v2_root,
                musl_native_root: &musl_native_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let (gawk_sources, gawk_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "gawk-stage",
            create_action: "creating create-new protected GNU Gawk stage root",
        },
        crate::stagex_gawk::materialize_authenticated_gawk_source,
        |sources, runtime_dir| {
            crate::stagex_gawk::derive_gawk_inventory(crate::stagex_gawk::GawkInventoryRequest {
                source_root: &sources.output_path,
                tcc_musl_v2_root: &tcc_musl_v2_root,
                musl_native_root: &musl_native_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok((grep_sources, grep_runtime, gawk_sources, gawk_runtime))
}

fn run_gnu_parser_and_bash_phases(
    ctx: &TransitionStageContext<'_>,
) -> Result<GnuParserAndBashArtifacts, StagexTransitionError> {
    debug_assert!(ctx.request.scratch_dir.join("m4-stage/runtime/output").is_dir());
    debug_assert!(ctx.request.scratch_dir.join("bash-stage/runtime/bash-2.05b").is_dir());
    let (bison_sources, bison_runtime, flex_sources, flex_runtime) = run_bison_and_flex_phases(ctx)?;
    let tcc_musl_v2_root = ctx.request.scratch_dir.join("tcc-musl-v2-stage/runtime/output");
    let musl_native_root = ctx.request.scratch_dir.join("musl-native-stage/runtime/output");
    let bash_full_runtime = run_derived_stage(
        ctx,
        StageDirSpec {
            dir_name: "bash-full-stage",
            create_action: "creating create-new protected full Bash stage root",
        },
        |runtime_dir| {
            crate::stagex_bash_full::derive_bash_full_inventory(crate::stagex_bash_full::BashFullInventoryRequest {
                configured_source_root: &ctx.request.scratch_dir.join("bash-stage/runtime/bash-2.05b"),
                tcc_musl_v2_root: &tcc_musl_v2_root,
                musl_native_root: &musl_native_root,
                make: &ctx.request.scratch_dir.join("make-stage/runtime/output/bin/make"),
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok(GnuParserAndBashArtifacts {
        bison_sources,
        bison_runtime,
        flex_sources,
        flex_runtime,
        bash_full_runtime,
    })
}

fn run_bison_and_flex_phases(
    ctx: &TransitionStageContext<'_>,
) -> Result<
    (
        crate::stagex_bison::BisonSourceMaterializationReport,
        crate::stagex_bison::BisonInventoryReport,
        crate::stagex_flex::FlexSourceMaterializationReport,
        crate::stagex_flex::FlexInventoryReport,
    ),
    StagexTransitionError,
> {
    debug_assert!(ctx.request.scratch_dir.join("m4-stage/runtime/output").is_dir());
    debug_assert!(ctx.request.scratch_dir.join("tcc-musl-v2-stage/runtime/output").is_dir());
    let tcc_musl_v2_root = ctx.request.scratch_dir.join("tcc-musl-v2-stage/runtime/output");
    let musl_native_root = ctx.request.scratch_dir.join("musl-native-stage/runtime/output");
    let m4_root = ctx.request.scratch_dir.join("m4-stage/runtime/output");
    let (bison_sources, bison_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "bison-stage",
            create_action: "creating create-new protected GNU Bison stage root",
        },
        crate::stagex_bison::materialize_authenticated_bison_source,
        |sources, runtime_dir| {
            crate::stagex_bison::derive_bison_inventory(crate::stagex_bison::BisonInventoryRequest {
                source_root: &sources.output_path,
                tcc_musl_v2_root: &tcc_musl_v2_root,
                musl_native_root: &musl_native_root,
                m4_root: &m4_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    let (flex_sources, flex_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "flex-stage",
            create_action: "creating create-new protected GNU Flex stage root",
        },
        crate::stagex_flex::materialize_authenticated_flex_source,
        |sources, runtime_dir| {
            crate::stagex_flex::derive_flex_inventory(crate::stagex_flex::FlexInventoryRequest {
                source_root: &sources.output_path,
                tcc_musl_v2_root: &tcc_musl_v2_root,
                musl_native_root: &musl_native_root,
                m4_root: &m4_root,
                scratch_dir: runtime_dir,
                protected_exec_enforced: true,
            })
        },
    )?;
    Ok((bison_sources, bison_runtime, flex_sources, flex_runtime))
}

fn run_binutils_stage(ctx: &TransitionStageContext<'_>) -> Result<BinutilsArtifacts, StagexTransitionError> {
    debug_assert!(ctx.request.scratch_dir.is_dir());
    debug_assert!(!ctx.manifest_authority.source_bundle_manifest_blake3.is_empty());
    let paths = BinutilsStagePaths::from_transition_root(ctx.request.scratch_dir);
    let (binutils_sources, binutils_runtime) = run_authenticated_source_stage(
        ctx,
        StageDirSpec {
            dir_name: "binutils-stage",
            create_action: "creating create-new protected binutils stage root",
        },
        crate::stagex_binutils::materialize_authenticated_binutils_source,
        |sources, _| crate::stagex_binutils::derive_binutils_inventory(paths.probe_request(&sources.output_path), true),
    )?;
    Ok(BinutilsArtifacts {
        binutils_sources,
        binutils_runtime,
    })
}

fn finalize_protected_transition(
    request: &StagexTransitionRequest<'_>,
    prepared: PreparedTransitionContext,
    completed: CompletedTransitionExecution,
) -> Result<StagexTransitionReport, StagexTransitionError> {
    debug_assert!(request.scratch_dir.is_dir());
    debug_assert!(!completed.seed_artifacts.hex0_promotion.source_entry_id.is_empty());
    write_protected_exec_audit(&request.scratch_dir.join(AUDIT_FILE_NAME), &completed.protected_exec_events)?;
    let mut audit_reports =
        empty_transition_audit_reports(completed.binutils_event_count, completed.full_artifacts.as_ref());
    if let Some(full) = completed.full_artifacts.as_ref() {
        populate_early_audit_reports(&mut audit_reports, full);
        populate_late_audit_reports(&mut audit_reports, full);
    }
    validate_transition_audit(&prepared.staged, audit_reports, &completed.protected_exec_events)?;
    let kaem_smoke_digest_blake3 = blake3_file_hex(&prepared.staged.kaem_smoke).map_err(protected_digest_error)?;
    let plan_digest_blake3 = stagex_plan_digest_blake3(&prepared.plan)
        .map_err(|error| StagexTransitionError::Plan(vec![error.to_string()]))?;
    let mut report = new_empty_transition_report(TransitionReportBase {
        plan_digest_blake3,
        source_state_digest_blake3: prepared.source_state_digest_blake3,
        kaem_smoke_digest_blake3,
        promotions: vec![
            completed.seed_artifacts.hex0_promotion,
            completed.seed_artifacts.kaem_promotion,
        ],
        protected_exec_events: completed.protected_exec_events,
    });
    if let Some(full) = completed.full_artifacts {
        populate_early_transition_report_fields(
            &mut report,
            full.stage0_and_mes,
            full.early_toolchain,
            full.archive_tools,
        );
        populate_mid_transition_report_fields(
            &mut report,
            full.early_shell_tools,
            full.musl_bootstrap,
            full.tcc_selfhost,
        );
        populate_late_transition_report_fields(
            &mut report,
            full.gnu_text_tools,
            full.gnu_parser_and_bash,
            full.binutils,
        );
    }
    write_json_create_new(&request.scratch_dir.join(REPORT_FILE_NAME), &report)?;
    Ok(report)
}

fn empty_transition_audit_reports<'a>(
    binutils_event_count: Option<usize>,
    full_artifacts: Option<&FullSourceTransitionArtifacts>,
) -> TransitionAuditReports<'a> {
    debug_assert!(binutils_event_count.is_none_or(|count| count > 0));
    debug_assert_eq!(binutils_event_count.is_some(), full_artifacts.is_some());
    TransitionAuditReports {
        stage0_full: None,
        mes_m2: None,
        mes_runtime: None,
        tinycc_runtime: None,
        tinycc27_runtime: None,
        make_runtime: None,
        gnu_patch_runtime: None,
        gzip_runtime: None,
        tar_runtime: None,
        sed_runtime: None,
        bzip2_runtime: None,
        coreutils_runtime: None,
        oyacc_runtime: None,
        bash_runtime: None,
        tcc_musl_prep_runtime: None,
        musl_runtime: None,
        tcc_musl_runtime: None,
        musl_pass2_runtime: None,
        tcc_musl_v2_runtime: None,
        tcc_selfhost_runtime: None,
        musl_native_runtime: None,
        m4_runtime: None,
        diffutils_runtime: None,
        grep_runtime: None,
        gawk_runtime: None,
        bison_runtime: None,
        flex_runtime: None,
        bash_full_runtime: None,
        binutils_runtime: None,
        binutils_event_count,
    }
}

fn populate_early_audit_reports<'a>(audit: &mut TransitionAuditReports<'a>, full: &'a FullSourceTransitionArtifacts) {
    debug_assert!(audit.stage0_full.is_none());
    audit.stage0_full = Some(&full.stage0_and_mes.stage0_full);
    audit.mes_m2 = Some(&full.stage0_and_mes.mes_m2);
    audit.mes_runtime = Some(&full.stage0_and_mes.mes_runtime);
    audit.tinycc_runtime = Some(&full.early_toolchain.tinycc_runtime);
    audit.tinycc27_runtime = Some(&full.early_toolchain.tinycc27_runtime);
    audit.make_runtime = Some(&full.early_toolchain.make_runtime);
    audit.gnu_patch_runtime = Some(&full.early_toolchain.gnu_patch_runtime);
    audit.gzip_runtime = Some(&full.archive_tools.gzip_runtime);
    audit.tar_runtime = Some(&full.archive_tools.tar_runtime);
    audit.sed_runtime = Some(&full.archive_tools.sed_runtime);
    audit.bzip2_runtime = Some(&full.archive_tools.bzip2_runtime);
    audit.coreutils_runtime = Some(&full.early_shell_tools.coreutils_runtime);
    audit.oyacc_runtime = Some(&full.early_shell_tools.oyacc_runtime);
    audit.bash_runtime = Some(&full.early_shell_tools.bash_runtime);
    debug_assert!(audit.bash_runtime.is_some());
}

fn populate_late_audit_reports<'a>(audit: &mut TransitionAuditReports<'a>, full: &'a FullSourceTransitionArtifacts) {
    debug_assert!(audit.tcc_musl_prep_runtime.is_none());
    audit.tcc_musl_prep_runtime = Some(&full.musl_bootstrap.tcc_musl_prep_runtime);
    audit.musl_runtime = Some(&full.musl_bootstrap.musl_runtime);
    audit.tcc_musl_runtime = Some(&full.musl_bootstrap.tcc_musl_runtime);
    audit.musl_pass2_runtime = Some(&full.musl_bootstrap.musl_pass2_runtime);
    audit.tcc_musl_v2_runtime = Some(&full.tcc_selfhost.tcc_musl_v2_runtime);
    audit.tcc_selfhost_runtime = Some(&full.tcc_selfhost.tcc_selfhost_runtime);
    audit.musl_native_runtime = Some(&full.tcc_selfhost.musl_native_runtime);
    audit.m4_runtime = Some(&full.gnu_text_tools.m4_runtime);
    audit.diffutils_runtime = Some(&full.gnu_text_tools.diffutils_runtime);
    audit.grep_runtime = Some(&full.gnu_text_tools.grep_runtime);
    audit.gawk_runtime = Some(&full.gnu_text_tools.gawk_runtime);
    audit.bison_runtime = Some(&full.gnu_parser_and_bash.bison_runtime);
    audit.flex_runtime = Some(&full.gnu_parser_and_bash.flex_runtime);
    audit.bash_full_runtime = Some(&full.gnu_parser_and_bash.bash_full_runtime);
    audit.binutils_runtime = Some(&full.binutils.binutils_runtime);
    debug_assert!(audit.binutils_runtime.is_some());
}

fn new_empty_transition_report(base: TransitionReportBase) -> StagexTransitionReport {
    debug_assert!(!base.plan_digest_blake3.is_empty());
    debug_assert!(!base.kaem_smoke_digest_blake3.is_empty());
    StagexTransitionReport {
        schema_version: STAGEX_TRANSITION_REPORT_SCHEMA_V1.to_string(),
        status: "complete".to_string(),
        plan_digest_blake3: base.plan_digest_blake3,
        source_state_digest_blake3: base.source_state_digest_blake3,
        seed_digest_blake3: HEX0_SEED_BLAKE3.to_string(),
        reproduced_hex0_digest_blake3: HEX0_SEED_BLAKE3.to_string(),
        kaem_digest_blake3: KAEM_OUTPUT_BLAKE3.to_string(),
        kaem_smoke_digest_blake3: base.kaem_smoke_digest_blake3,
        stage0_full: None,
        mes_m2: None,
        mes_runtime: None,
        tinycc_sources: None,
        tinycc_runtime: None,
        tinycc27_sources: None,
        tinycc27_runtime: None,
        make_sources: None,
        make_runtime: None,
        gnu_patch_sources: None,
        gnu_patch_runtime: None,
        gzip_sources: None,
        gzip_runtime: None,
        tar_sources: None,
        tar_runtime: None,
        sed_sources: None,
        sed_runtime: None,
        bzip2_sources: None,
        bzip2_runtime: None,
        coreutils_sources: None,
        coreutils_runtime: None,
        oyacc_sources: None,
        oyacc_runtime: None,
        bash_sources: None,
        bash_runtime: None,
        tcc_musl_prep_runtime: None,
        musl_sources: None,
        musl_runtime: None,
        tcc_musl_runtime: None,
        musl_pass2_runtime: None,
        tcc_musl_v2_runtime: None,
        tcc_selfhost_runtime: None,
        musl_native_runtime: None,
        m4_sources: None,
        m4_runtime: None,
        diffutils_sources: None,
        diffutils_runtime: None,
        grep_sources: None,
        grep_runtime: None,
        gawk_sources: None,
        gawk_runtime: None,
        bison_sources: None,
        bison_runtime: None,
        flex_sources: None,
        flex_runtime: None,
        bash_full_runtime: None,
        binutils_sources: None,
        binutils_runtime: None,
        fallback_events: Vec::new(),
        promotions: base.promotions,
        protected_exec_events: base.protected_exec_events,
    }
}

fn populate_early_transition_report_fields(
    report: &mut StagexTransitionReport,
    stage0_and_mes: Stage0AndMesArtifacts,
    early_toolchain: EarlyToolchainArtifacts,
    archive_tools: ArchiveToolsArtifacts,
) {
    debug_assert!(report.stage0_full.is_none());
    report.stage0_full = Some(stage0_and_mes.stage0_full);
    report.mes_m2 = Some(stage0_and_mes.mes_m2);
    report.mes_runtime = Some(stage0_and_mes.mes_runtime);
    report.tinycc_sources = Some(early_toolchain.tinycc_sources);
    report.tinycc_runtime = Some(early_toolchain.tinycc_runtime);
    report.tinycc27_sources = Some(early_toolchain.tinycc27_sources);
    report.tinycc27_runtime = Some(early_toolchain.tinycc27_runtime);
    report.make_sources = Some(early_toolchain.make_sources);
    report.make_runtime = Some(early_toolchain.make_runtime);
    report.gnu_patch_sources = Some(early_toolchain.gnu_patch_sources);
    report.gnu_patch_runtime = Some(early_toolchain.gnu_patch_runtime);
    report.gzip_sources = Some(archive_tools.gzip_sources);
    report.gzip_runtime = Some(archive_tools.gzip_runtime);
    report.tar_sources = Some(archive_tools.tar_sources);
    report.tar_runtime = Some(archive_tools.tar_runtime);
    report.sed_sources = Some(archive_tools.sed_sources);
    report.sed_runtime = Some(archive_tools.sed_runtime);
    report.bzip2_sources = Some(archive_tools.bzip2_sources);
    report.bzip2_runtime = Some(archive_tools.bzip2_runtime);
    debug_assert!(report.bzip2_runtime.is_some());
}

fn populate_mid_transition_report_fields(
    report: &mut StagexTransitionReport,
    early_shell_tools: EarlyShellToolsArtifacts,
    musl_bootstrap: MuslBootstrapArtifacts,
    tcc_selfhost: TccSelfhostArtifacts,
) {
    debug_assert!(report.coreutils_sources.is_none());
    report.coreutils_sources = Some(early_shell_tools.coreutils_sources);
    report.coreutils_runtime = Some(early_shell_tools.coreutils_runtime);
    report.oyacc_sources = Some(early_shell_tools.oyacc_sources);
    report.oyacc_runtime = Some(early_shell_tools.oyacc_runtime);
    report.bash_sources = Some(early_shell_tools.bash_sources);
    report.bash_runtime = Some(early_shell_tools.bash_runtime);
    report.tcc_musl_prep_runtime = Some(musl_bootstrap.tcc_musl_prep_runtime);
    report.musl_sources = Some(musl_bootstrap.musl_sources);
    report.musl_runtime = Some(musl_bootstrap.musl_runtime);
    report.tcc_musl_runtime = Some(musl_bootstrap.tcc_musl_runtime);
    report.musl_pass2_runtime = Some(musl_bootstrap.musl_pass2_runtime);
    report.tcc_musl_v2_runtime = Some(tcc_selfhost.tcc_musl_v2_runtime);
    report.tcc_selfhost_runtime = Some(tcc_selfhost.tcc_selfhost_runtime);
    report.musl_native_runtime = Some(tcc_selfhost.musl_native_runtime);
    debug_assert!(report.musl_native_runtime.is_some());
}

fn populate_late_transition_report_fields(
    report: &mut StagexTransitionReport,
    gnu_text_tools: GnuTextToolsArtifacts,
    gnu_parser_and_bash: GnuParserAndBashArtifacts,
    binutils: BinutilsArtifacts,
) {
    debug_assert!(report.m4_sources.is_none());
    report.m4_sources = Some(gnu_text_tools.m4_sources);
    report.m4_runtime = Some(gnu_text_tools.m4_runtime);
    report.diffutils_sources = Some(gnu_text_tools.diffutils_sources);
    report.diffutils_runtime = Some(gnu_text_tools.diffutils_runtime);
    report.grep_sources = Some(gnu_text_tools.grep_sources);
    report.grep_runtime = Some(gnu_text_tools.grep_runtime);
    report.gawk_sources = Some(gnu_text_tools.gawk_sources);
    report.gawk_runtime = Some(gnu_text_tools.gawk_runtime);
    report.bison_sources = Some(gnu_parser_and_bash.bison_sources);
    report.bison_runtime = Some(gnu_parser_and_bash.bison_runtime);
    report.flex_sources = Some(gnu_parser_and_bash.flex_sources);
    report.flex_runtime = Some(gnu_parser_and_bash.flex_runtime);
    report.bash_full_runtime = Some(gnu_parser_and_bash.bash_full_runtime);
    report.binutils_sources = Some(binutils.binutils_sources);
    report.binutils_runtime = Some(binutils.binutils_runtime);
    debug_assert!(report.binutils_runtime.is_some());
}

fn validate_optional_source_bundle(
    source_bundle_path: Option<&Path>,
    manifest_authority: &TransitionManifestAuthority,
) -> Result<(), StagexTransitionError> {
    let Some(source_bundle_path) = source_bundle_path else {
        return Ok(());
    };
    let manifest = crate::source_bundle::read_source_bundle(source_bundle_path)
        .map_err(|error| StagexTransitionError::InvalidInput(error.to_string()))?;
    if manifest.manifest_blake3 != manifest_authority.source_bundle_manifest_blake3 {
        return Err(StagexTransitionError::InvalidInput(format!(
            "Stage0 source bundle BLAKE3 mismatch: expected {}, observed {}",
            manifest_authority.source_bundle_manifest_blake3, manifest.manifest_blake3
        )));
    }
    assert!(!manifest.records.is_empty());
    assert_eq!(manifest.manifest_blake3, manifest_authority.source_bundle_manifest_blake3);
    Ok(())
}

fn load_transition_manifest_authority(path: &Path) -> Result<TransitionManifestAuthority, StagexTransitionError> {
    let bytes = fs::read(path).map_err(|source| io_error("reading StageX transition manifest", source))?;
    validate_size("transition manifest", bytes.len(), LINEAGE_MANIFEST_MAX_BYTES)?;
    let manifest = crate::bootstrap_source_root::validate_stagex_lineage_manifest(&bytes).map_err(|diagnostics| {
        StagexTransitionError::InvalidInput(crate::bootstrap_source_root::format_diagnostics(&diagnostics))
    })?;
    let source_bundle_manifest_blake3 = validate_transition_manifest_fields(&manifest)?;
    Ok(TransitionManifestAuthority {
        digest_blake3: blake3::hash(&bytes).to_hex().to_string(),
        source_bundle_manifest_blake3,
    })
}

fn stage_transition_inputs(
    request: &StagexTransitionRequest<'_>,
) -> Result<StagedTransitionPaths, StagexTransitionError> {
    if request.scratch_dir.exists() {
        return Err(StagexTransitionError::InvalidInput(format!(
            "scratch path already exists: {}",
            request.scratch_dir.display()
        )));
    }
    fs::create_dir(request.scratch_dir).map_err(|source| io_error("creating StageX scratch", source))?;
    let seed_bytes = read_checked_input(request.seed_path, "hex0 seed", HEX0_SEED_BLAKE3, AUDIT_SEED_MAX_BYTES)?;
    let seed_len = u32::try_from(seed_bytes.len())
        .map_err(|_| StagexTransitionError::InvalidInput("hex0 seed length exceeds u32".to_string()))?;
    if seed_len != HEX0_SEED_BYTES {
        return Err(StagexTransitionError::InvalidInput(format!(
            "hex0 seed has {seed_len} bytes; expected {HEX0_SEED_BYTES}"
        )));
    }
    let hex0_source_bytes =
        read_checked_input(request.hex0_source_path, "hex0 source", HEX0_SOURCE_BLAKE3, SOURCE_FILE_MAX_BYTES)?;
    let kaem_source_bytes =
        read_checked_input(request.kaem_source_path, "kaem source", KAEM_SOURCE_BLAKE3, SOURCE_FILE_MAX_BYTES)?;

    let staged = StagedTransitionPaths {
        seed: request.scratch_dir.join("hex0-seed"),
        hex0_source: request.scratch_dir.join("hex0_AMD64.hex0"),
        kaem_source: request.scratch_dir.join("kaem-minimal.hex0"),
        reproduced_hex0: request.scratch_dir.join("hex0-reproduced"),
        kaem: request.scratch_dir.join("kaem-0"),
        kaem_smoke_script: request.scratch_dir.join("kaem-smoke.kaem"),
        kaem_smoke: request.scratch_dir.join("kaem-smoke.txt"),
    };
    write_file_create_new(&staged.seed, &seed_bytes)?;
    write_file_create_new(&staged.hex0_source, &hex0_source_bytes)?;
    write_file_create_new(&staged.kaem_source, &kaem_source_bytes)?;
    write_file_create_new(&staged.kaem_smoke_script, &[])?;
    set_executable_owner_only(&staged.seed)?;
    Ok(staged)
}

fn source_state_digest(
    staged: &StagedTransitionPaths,
    source_bundle_manifest_blake3: Option<&str>,
) -> Result<String, StagexTransitionError> {
    let seed = fs::read(&staged.seed).map_err(|source| io_error("reading staged seed", source))?;
    let hex0_source = fs::read(&staged.hex0_source).map_err(|source| io_error("reading staged hex0 source", source))?;
    let kaem_source = fs::read(&staged.kaem_source).map_err(|source| io_error("reading staged kaem source", source))?;
    let kaem_smoke_script =
        fs::read(&staged.kaem_smoke_script).map_err(|source| io_error("reading staged kaem smoke script", source))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(SOURCE_STATE_DOMAIN);
    update_length_bound_bytes(&mut hasher, &seed)?;
    update_length_bound_bytes(&mut hasher, &hex0_source)?;
    update_length_bound_bytes(&mut hasher, &kaem_source)?;
    update_length_bound_bytes(&mut hasher, &kaem_smoke_script)?;
    if let Some(source_bundle_manifest_blake3) = source_bundle_manifest_blake3 {
        update_length_bound_bytes(&mut hasher, source_bundle_manifest_blake3.as_bytes())?;
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn run_hex0_reproduction(staged: &StagedTransitionPaths) -> Result<(), StagexTransitionError> {
    run_bounded_command(BoundedCommandRequest {
        executable: &staged.seed,
        args: &[staged.hex0_source.clone(), staged.reproduced_hex0.clone()],
        current_dir: staged.seed.parent().expect("staged seed has parent"),
        stderr_path: &staged.seed.with_extension("stderr"),
        retry_generated_etxtbsy: false,
    })?;
    let reproduced = read_checked_output(&staged.reproduced_hex0, "reproduced hex0", GENERATED_EXECUTABLE_MAX_BYTES)?;
    validate_bytes_digest("reproduced hex0", &reproduced, HEX0_SEED_BLAKE3)?;
    set_executable_owner_only(&staged.reproduced_hex0)?;
    Ok(())
}

fn run_kaem_materialization(staged: &StagedTransitionPaths) -> Result<(), StagexTransitionError> {
    run_bounded_command(BoundedCommandRequest {
        executable: &staged.reproduced_hex0,
        args: &[staged.kaem_source.clone(), staged.kaem.clone()],
        current_dir: staged.seed.parent().expect("staged seed has parent"),
        stderr_path: &staged.reproduced_hex0.with_extension("stderr"),
        retry_generated_etxtbsy: true,
    })?;
    let kaem = read_checked_output(&staged.kaem, "kaem-0", GENERATED_EXECUTABLE_MAX_BYTES)?;
    validate_bytes_digest("kaem-0", &kaem, KAEM_OUTPUT_BLAKE3)?;
    set_executable_owner_only(&staged.kaem)?;
    Ok(())
}

fn run_kaem_smoke(staged: &StagedTransitionPaths) -> Result<(), StagexTransitionError> {
    run_bounded_command(BoundedCommandRequest {
        executable: &staged.kaem,
        args: std::slice::from_ref(&staged.kaem_smoke_script),
        current_dir: staged.seed.parent().expect("staged seed has parent"),
        stderr_path: &staged.kaem.with_extension("stderr"),
        retry_generated_etxtbsy: true,
    })?;
    write_file_create_new(&staged.kaem_smoke, KAEM_SMOKE_MARKER)
}

fn run_bounded_command(request: BoundedCommandRequest<'_>) -> Result<ExitStatus, StagexTransitionError> {
    let mut attempt: u32 = 0;
    while attempt < GENERATED_LAUNCH_MAX_ATTEMPTS {
        attempt = attempt.saturating_add(1);
        let result = run_bounded_command_once(&request);
        match result {
            Err(StagexTransitionError::ProcessSpawn { source, .. })
                if request.retry_generated_etxtbsy && source.raw_os_error() == Some(libc::ETXTBSY) =>
            {
                thread::sleep(Duration::from_millis(GENERATED_LAUNCH_RETRY_DELAY_MS));
            }
            Err(StagexTransitionError::ProcessFailure { exit_code, stderr, .. })
                if request.retry_generated_etxtbsy
                    && exit_code == Some(ETXTBSY_EXIT_CODE)
                    && stderr.contains(ETXTBSY_STDERR_MARKER) =>
            {
                thread::sleep(Duration::from_millis(GENERATED_LAUNCH_RETRY_DELAY_MS));
            }
            result => return result,
        }
    }
    Err(StagexTransitionError::ProcessSpawn {
        executable: request.executable.to_path_buf(),
        source: io::Error::from_raw_os_error(libc::ETXTBSY),
    })
}

fn run_bounded_command_once(request: &BoundedCommandRequest<'_>) -> Result<ExitStatus, StagexTransitionError> {
    let stderr_file =
        File::create(request.stderr_path).map_err(|source| io_error("creating StageX stderr file", source))?;
    let mut command = Command::new(request.executable);
    command
        .args(request.args)
        .current_dir(request.current_dir)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));
    let mut child = command.spawn().map_err(|source| StagexTransitionError::ProcessSpawn {
        executable: request.executable.to_path_buf(),
        source,
    })?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(|source| io_error("waiting for StageX process", source))? {
            return classify_process_status(request, status);
        }
        if started.elapsed() >= Duration::from_millis(STAGE_TIMEOUT_MS) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(StagexTransitionError::ProcessTimeout {
                executable: request.executable.to_path_buf(),
                timeout_ms: STAGE_TIMEOUT_MS,
            });
        }
        thread::sleep(Duration::from_millis(PROCESS_POLL_MS));
    }
}

fn classify_process_status(
    request: &BoundedCommandRequest<'_>,
    status: ExitStatus,
) -> Result<ExitStatus, StagexTransitionError> {
    let stderr = read_bounded_stderr(request.stderr_path)?;
    if status.success() {
        return Ok(status);
    }
    Err(StagexTransitionError::ProcessFailure {
        executable: request.executable.to_path_buf(),
        exit_code: status.code(),
        stderr,
    })
}

fn read_bounded_stderr(path: &Path) -> Result<String, StagexTransitionError> {
    let metadata = fs::metadata(path).map_err(|source| io_error("reading StageX stderr metadata", source))?;
    if metadata.len() > PROCESS_STDERR_MAX_BYTES {
        return Err(StagexTransitionError::SizeLimit {
            role: "process stderr".to_string(),
            actual_bytes: metadata.len(),
            limit_bytes: PROCESS_STDERR_MAX_BYTES,
        });
    }
    let bytes = fs::read(path).map_err(|source| io_error("reading StageX stderr", source))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn promote_executable(
    supervisor: &ProtectedSeccompSupervisor,
    stage_id: &str,
    path: &Path,
    expected_digest: &str,
) -> Result<OutputPromotionRecord, StagexTransitionError> {
    let actual_digest = blake3_file_hex(path).map_err(protected_digest_error)?;
    if actual_digest != expected_digest {
        return Err(StagexTransitionError::DigestMismatch {
            role: stage_id.to_string(),
            expected: expected_digest.to_string(),
            actual: actual_digest,
        });
    }
    supervisor
        .promote_verified_output(stage_id, &["format=raw".to_string()], &[PromotedExecutable {
            path: path.to_path_buf(),
            digest_hex: expected_digest.to_string(),
        }])
        .map_err(|error| StagexTransitionError::ProtectedExec(error.to_string()))
}

fn read_checked_input(
    path: &Path,
    role: &str,
    expected_digest: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, StagexTransitionError> {
    let bytes = fs::read(path).map_err(|source| io_error(&format!("reading StageX {role}"), source))?;
    validate_size(role, bytes.len(), max_bytes)?;
    validate_bytes_digest(role, &bytes, expected_digest)?;
    Ok(bytes)
}

fn read_checked_output(path: &Path, role: &str, max_bytes: u64) -> Result<Vec<u8>, StagexTransitionError> {
    let bytes = fs::read(path).map_err(|source| io_error(&format!("reading StageX {role}"), source))?;
    validate_size(role, bytes.len(), max_bytes)?;
    Ok(bytes)
}

fn validate_size(role: &str, len: usize, max_bytes: u64) -> Result<(), StagexTransitionError> {
    let actual_bytes = u64::try_from(len)
        .map_err(|_| StagexTransitionError::InvalidInput(format!("{role} byte length exceeds u64")))?;
    if actual_bytes > max_bytes {
        return Err(StagexTransitionError::SizeLimit {
            role: role.to_string(),
            actual_bytes,
            limit_bytes: max_bytes,
        });
    }
    Ok(())
}

fn validate_bytes_digest(role: &str, bytes: &[u8], expected: &str) -> Result<(), StagexTransitionError> {
    let actual = blake3::hash(bytes).to_hex().to_string();
    if actual == expected {
        return Ok(());
    }
    Err(StagexTransitionError::DigestMismatch {
        role: role.to_string(),
        expected: expected.to_string(),
        actual,
    })
}

fn write_file_create_new(path: &Path, bytes: &[u8]) -> Result<(), StagexTransitionError> {
    use std::io::Write;
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|source| io_error(&format!("creating {}", path.display()), source))?;
    file.write_all(bytes).map_err(|source| io_error(&format!("writing {}", path.display()), source))?;
    file.sync_all().map_err(|source| io_error(&format!("syncing {}", path.display()), source))?;
    Ok(())
}

fn write_json_create_new<T: Serialize>(path: &Path, value: &T) -> Result<(), StagexTransitionError> {
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| StagexTransitionError::InvalidInput(format!("serializing {}: {error}", path.display())))?;
    bytes.push(b'\n');
    write_file_create_new(path, &bytes)
}

fn set_executable_owner_only(path: &Path) -> Result<(), StagexTransitionError> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path)
        .map_err(|source| io_error(&format!("reading permissions for {}", path.display()), source))?
        .permissions();
    permissions.set_mode(EXECUTABLE_MODE_OWNER_ONLY);
    fs::set_permissions(path, permissions)
        .map_err(|source| io_error(&format!("setting executable mode for {}", path.display()), source))
}

fn io_error(action: &str, source: io::Error) -> StagexTransitionError {
    StagexTransitionError::Io {
        action: action.to_string(),
        source,
    }
}

fn protected_digest_error(error: crate::protected_exec::Stage0InventoryGenerationError) -> StagexTransitionError {
    StagexTransitionError::ProtectedExec(error.to_string())
}
