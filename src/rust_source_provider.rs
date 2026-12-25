#![forbid(unsafe_code)]

//! Shell/orchestration for the source-built Rust compiler/sysroot provider.
//!
//! This module performs filesystem work around the pure provider metadata
//! validator in `source_toolchain_closure`. It fails closed unless every
//! source-built stage reaches a validated final provider candidate; only then
//! does it copy that candidate into the requested provider output directory.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Output;
use std::time::Duration;

use mantle_application_contract::bootstrap_effects::BootstrapEffect;

use crate::full_source_rust_binding::FULL_SOURCE_RUST_STAGE_PARALLEL_JOB_COUNT_MAX;
use crate::full_source_rust_binding::FullSourceRustHostToolRole;
use crate::full_source_rust_binding_shell::FullSourceRustExecutionContext;
use crate::rust_bootstrap_patch_plan::RustBootstrapPatchCapabilities;
use crate::rust_bootstrap_patch_plan::RustBootstrapPatchOperation;
use crate::rust_bootstrap_patch_plan::RustBootstrapPatchOperationKind;
use crate::rust_bootstrap_patch_plan::RustBootstrapPatchPhase;
use crate::rust_bootstrap_patch_plan::RustBootstrapPatchPlan;
use crate::rust_bootstrap_patch_plan::RustBootstrapPatchPlanInput;
use crate::rust_bootstrap_patch_plan::RustBootstrapPatchSourceIdentity;
use crate::rust_bootstrap_patch_plan::RustBootstrapPatchStage;
use crate::rust_bootstrap_patch_plan::derive_rust_bootstrap_patch_plan;
use crate::source_toolchain_closure::RUST_SOURCE_PROVIDER_ID;
use crate::source_toolchain_closure::RUST_SOURCE_PROVIDER_METADATA_PATH;
use crate::source_toolchain_closure::RUST_SOURCE_PROVIDER_RECEIPT_SCHEMA;
use crate::source_toolchain_closure::RustProviderArtifact;
use crate::source_toolchain_closure::RustProviderBuildReceiptIdentity;
use crate::source_toolchain_closure::RustProviderObservedArtifact;
use crate::source_toolchain_closure::RustProviderObservedBuildReceipt;
use crate::source_toolchain_closure::RustProviderReceiptArtifact;
use crate::source_toolchain_closure::RustProviderReceiptStep;
use crate::source_toolchain_closure::RustProviderRole;
use crate::source_toolchain_closure::RustProviderSourceIdentity;
use crate::source_toolchain_closure::RustSourceProviderBootstrapOutput;
use crate::source_toolchain_closure::RustSourceProviderBootstrapPlan;
use crate::source_toolchain_closure::RustSourceProviderBootstrapPlanValidation;
use crate::source_toolchain_closure::RustSourceProviderBootstrapSource;
use crate::source_toolchain_closure::RustSourceProviderBootstrapStage;
use crate::source_toolchain_closure::RustSourceProviderBootstrapStageKind;
use crate::source_toolchain_closure::RustSourceProviderBuildReceipt;
use crate::source_toolchain_closure::RustSourceProviderMetadata;
use crate::source_toolchain_closure::RustSourceProviderProvenance;
use crate::source_toolchain_closure::RustSourceProviderValidation;
use crate::source_toolchain_closure::ToolchainBuildReceiptKind;
use crate::source_toolchain_closure::ToolchainSourceKind;

mod dynamic_tools;
mod first_stage_script;
mod receipts;
mod rustc_stage_script;
mod source_fetch;
#[cfg(test)]
mod tests;

use dynamic_tools::*;
pub(crate) use first_stage_script::push_first_stage_target_cc_wrapper;
use first_stage_script::*;
use receipts::*;
pub(crate) use rustc_stage_script::push_rustc_source_target_cc_wrapper;
use rustc_stage_script::*;
use source_fetch::*;

fn rust_capability<T>(
    effect: BootstrapEffect,
    run: impl FnOnce() -> Result<T, RustSourceProviderError>,
) -> Result<T, RustSourceProviderError> {
    let mut port = crate::bootstrap_effect_port::BootstrapPort::new(&[(effect, 1)])
        .map_err(|error| RustSourceProviderError::Validate(error.to_string()))?;
    let result = port.call(effect, run);
    port.finish_with(result, |outcome| {
        RustSourceProviderError::Validate(format!("Rust provider effects inconsistent: {outcome:?}"))
    })
}

fn rust_io_capability<T>(effect: BootstrapEffect, run: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut port = crate::bootstrap_effect_port::BootstrapPort::new(&[(effect, 1)])
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let result = port.call(effect, run);
    port.finish_with(result, |outcome| {
        std::io::Error::other(format!("Rust provider effects inconsistent: {outcome:?}"))
    })
}

pub(crate) const RUST_SOURCE_PROVIDER_BLOCKED_REASON: &str = "source-built Rust provider completion remains pending until every planned stage passes and the validated final provider is published";

const DIRECTORY_DIGEST_MAX_ENTRIES: usize = 1_000_000;
const GENERATED_SCRIPT_LAUNCH_MAX_ATTEMPTS: u32 = 16;
const GENERATED_SCRIPT_LAUNCH_RETRY_DELAY_MS: u64 = 20;
const SHELL_COMMAND_NOT_EXECUTABLE_EXIT_CODE: i32 = 126;
const TEXT_FILE_BUSY_MESSAGE: &str = "Text file busy";
// Pinned mrustc's minicargo launched two writers for one host sysroot archive at four jobs.
// mrustc v0.12.0's README recommends PARLEVEL=1 outside experiments; serial scheduling
// prevents concurrent writes to that archive.
const FIRST_STAGE_JOB_COUNT: u32 = 1;
const RUST_BOOTSTRAP_JOB_COUNT: u32 = 4;
#[cfg(test)]
#[cfg(unix)]
const UNIX_EXIT_STATUS_SHIFT_BITS: u32 = 8;
const _: () = assert!(GENERATED_SCRIPT_LAUNCH_MAX_ATTEMPTS > 1);
const _: () = assert!(GENERATED_SCRIPT_LAUNCH_RETRY_DELAY_MS > 0);
const _: () = assert!(SHELL_COMMAND_NOT_EXECUTABLE_EXIT_CODE > 1);
const _: () = assert!(FIRST_STAGE_JOB_COUNT == 1);
const _: () = assert!(RUST_BOOTSTRAP_JOB_COUNT > 0);
const _: () = assert!(RUST_BOOTSTRAP_JOB_COUNT <= FULL_SOURCE_RUST_STAGE_PARALLEL_JOB_COUNT_MAX);
const ELF_MAGIC: [u8; ELF_MAGIC_LEN] = [0x7f, b'E', b'L', b'F'];
const ELF_MAGIC_LEN: usize = 4;
const BLAKE3_DIGEST_HEX_LEN: usize = 64;
const RUST_SOURCE_PROVIDER_PLAN_FILE: &str = "rust-source-plan.ncl";
const FIRST_STAGE_PLAN_SCHEMA: &str = "mantle-rust-source-provider-first-stage-plan-v1";
const FIRST_STAGE_PLAN_FILE: &str = "mrustc-first-stage-plan.json";
const FIRST_STAGE_SOURCES_MANIFEST_SCHEMA: &str = "mantle-rust-source-provider-first-stage-sources-v1";
const FIRST_STAGE_SOURCES_MANIFEST_FILE: &str = "mrustc-first-stage-sources.json";
const FIRST_STAGE_BUILD_MANIFEST_SCHEMA: &str = "mantle-rust-source-provider-first-stage-build-v1";
const FIRST_STAGE_BUILD_MANIFEST_FILE: &str = "mrustc-first-stage-build.json";
const FIRST_STAGE_BUILD_LOG_FILE: &str = "mrustc-first-stage-build.log";
const FIRST_STAGE_PROVIDER_CANDIDATE_SCHEMA: &str = "mantle-rust-source-provider-first-stage-candidate-v1";
const FIRST_STAGE_PROVIDER_CANDIDATE_DIR: &str = "mrustc-first-stage-provider-candidate";
const FIRST_STAGE_PROVIDER_CANDIDATE_MANIFEST_FILE: &str = "mrustc-first-stage-provider-candidate.json";
const FIRST_STAGE_PROVIDER_CANDIDATE_SMOKE_DIR: &str = "mrustc-first-stage-provider-candidate-smoke";
const FIRST_STAGE_PROVIDER_CANDIDATE_SMOKE_WORK_DIR: &str = "work";
const FIRST_STAGE_PROVIDER_RECEIPT_RELATIVE_PATH: &str = "share/mantle-rust-provider/receipts/build.json";
const FIRST_STAGE_PROVIDER_RECEIPT_ID: &str = "mrustc-first-stage-build";
const FIRST_STAGE_PROVIDER_RECEIPT_NAME: &str = "mrustc-first-stage-build-receipt";
const FIRST_STAGE_PROVIDER_BUILD_RECIPE: &str = "mrustc-first-stage-source-route";
const RUSTC_STAGE1_PLAN_SCHEMA: &str = "mantle-rust-source-provider-rustc-stage1-plan-v1";
const RUSTC_STAGE1_PLAN_FILE: &str = "rustc-stage1-plan.json";
const RUSTC_STAGE1_SOURCES_MANIFEST_SCHEMA: &str = "mantle-rust-source-provider-rustc-stage1-sources-v1";
const RUSTC_STAGE1_SOURCES_MANIFEST_FILE: &str = "rustc-stage1-sources.json";
const RUSTC_STAGE1_ARCHIVE_DIR: &str = "rustc-stage1-archives";
const RUSTC_STAGE1_SOURCE_DIR: &str = "rustc-stage1-sources";
const RUSTC_STAGE1_BUILD_DIR: &str = "rustc-stage1-build";
const RUSTC_STAGE1_OUTPUT_DIR: &str = "rustc-stage1-output";
const RUSTC_STAGE1_BUILD_MANIFEST_SCHEMA: &str = "mantle-rust-source-provider-rustc-stage1-build-v1";
const RUSTC_STAGE1_BUILD_MANIFEST_FILE: &str = "rustc-stage1-build.json";
const RUSTC_STAGE1_BUILD_LOG_FILE: &str = "rustc-stage1-build.log";
const RUSTC_STAGE1_SCRIPT_FILE: &str = "run-rustc-stage1.sh";
const RUSTC_STAGE1_CHAIN_DIR: &str = "rustc-stage1-chain";
const RUSTC_STAGE1_CHAIN_MAX_STAGES: usize = 8;
const RUSTC_STAGE1_PROVIDER_CANDIDATE_SCHEMA: &str = "mantle-rust-source-provider-rustc-stage1-candidate-v1";
const RUSTC_STAGE1_PROVIDER_CANDIDATE_DIR: &str = "rustc-stage1-provider-candidate";
const RUSTC_STAGE1_PROVIDER_CANDIDATE_MANIFEST_FILE: &str = "rustc-stage1-provider-candidate.json";
const RUSTC_STAGE1_PROVIDER_CANDIDATE_SMOKE_DIR: &str = "rustc-stage1-provider-candidate-smoke";
const RUSTC_STAGE1_PROVIDER_CANDIDATE_SMOKE_WORK_DIR: &str = "work";
const RUSTC_STAGE1_PROVIDER_RECEIPT_RELATIVE_PATH: &str = "share/mantle-rust-provider/receipts/rustc-stage1-build.json";
const RUSTC_STAGE1_PROVIDER_RECEIPT_ID: &str = "rustc-stage1-build";
const RUSTC_STAGE1_PROVIDER_RECEIPT_NAME: &str = "rustc-stage1-build-receipt";
const RUSTC_STAGE1_PROVIDER_BUILD_RECIPE: &str = "rustc-stage1-source-route";
const RUSTC_STAGE1_SOURCE_BUILD_SCRIPT: &str = "mantle-rustc-stage1-build.sh";
const RUSTC_STAGE1_GENERATED_BUILD_SCRIPT: &str = "mantle-generated-rustc-stage1-build.sh";
const RUSTC_STAGE1_XPY_GOALS: &str = "install rustc cargo library/std";
const RUSTC_STAGE1_BOOTSTRAP_TOOLS_JSON: &str = "[\"cargo\"]";
const RUSTC_STAGE1_SHELL_PROGRAM: &str = "sh";
const RUSTC_FINAL_DIR: &str = "rustc-final";
const RUSTC_FINAL_PLAN_SCHEMA: &str = "mantle-rust-source-provider-rustc-final-plan-v1";
const RUSTC_FINAL_PLAN_FILE: &str = "rustc-final-plan.json";
const RUSTC_FINAL_SOURCES_MANIFEST_SCHEMA: &str = "mantle-rust-source-provider-rustc-final-sources-v1";
const RUSTC_FINAL_SOURCES_MANIFEST_FILE: &str = "rustc-final-sources.json";
const RUSTC_FINAL_ARCHIVE_DIR: &str = "rustc-final-archives";
const RUSTC_FINAL_SOURCE_DIR: &str = "rustc-final-sources";
const RUSTC_FINAL_BUILD_DIR: &str = "rustc-final-build";
const RUSTC_FINAL_OUTPUT_DIR: &str = "rustc-final-output";
const RUSTC_FINAL_BUILD_MANIFEST_SCHEMA: &str = "mantle-rust-source-provider-rustc-final-build-v1";
const RUSTC_FINAL_BUILD_MANIFEST_FILE: &str = "rustc-final-build.json";
const RUSTC_FINAL_BUILD_LOG_FILE: &str = "rustc-final-build.log";
const RUSTC_FINAL_SCRIPT_FILE: &str = "run-rustc-final.sh";
const RUSTC_FINAL_PROVIDER_CANDIDATE_SCHEMA: &str = "mantle-rust-source-provider-rustc-final-candidate-v1";
const RUSTC_FINAL_PROVIDER_CANDIDATE_DIR: &str = "rustc-final-provider-candidate";
const RUSTC_FINAL_PROVIDER_CANDIDATE_MANIFEST_FILE: &str = "rustc-final-provider-candidate.json";
const RUSTC_FINAL_PROVIDER_CANDIDATE_SMOKE_DIR: &str = "rustc-final-provider-candidate-smoke";
const RUSTC_FINAL_PROVIDER_CANDIDATE_SMOKE_WORK_DIR: &str = "work";
const RUSTC_FINAL_PROVIDER_RECEIPT_RELATIVE_PATH: &str = "share/mantle-rust-provider/receipts/build.json";
const RUSTC_FINAL_PROVIDER_RECEIPT_ID: &str = "rust-final-build";
const RUSTC_FINAL_PROVIDER_RECEIPT_NAME: &str = "rust-final-build-receipt";
const RUSTC_FINAL_PROVIDER_BUILD_RECIPE: &str = "rust-final-source-route";
const STAGE_CONSTRUCTION_EVIDENCE_RELATIVE_DIR: &str = "share/mantle-rust-provider/construction-evidence";
const STAGE_CONSTRUCTION_EVIDENCE_FILE_COUNT: usize = 6;
const STAGE_EVIDENCE_PLAN_FILE: &str = "stage-plan.json";
const STAGE_EVIDENCE_SCRIPT_FILE: &str = "stage-script.sh";
const STAGE_EVIDENCE_BUILD_FILE: &str = "stage-build.json";
const STAGE_EVIDENCE_RECEIPT_FILE: &str = "provider-receipt.json";
const STAGE_EVIDENCE_METADATA_FILE: &str = "provider-metadata.json";
const STAGE_EVIDENCE_SMOKE_FILE: &str = "smoke-summary.json";
const RUSTC_FINAL_SOURCE_BUILD_SCRIPT: &str = "mantle-rustc-final-build.sh";
const RUSTC_FINAL_GENERATED_BUILD_SCRIPT: &str = "mantle-generated-rustc-final-build.sh";
const RUSTC_FINAL_XPY_GOALS: &str = "install rustc cargo library/std";
const RUSTC_FINAL_BOOTSTRAP_TOOLS_JSON: &str = "[\"cargo\", \"rustdoc\"]";
const RUSTC_FINAL_SHELL_PROGRAM: &str = "sh";
const RUSTC_SOURCE_XPY_SCRIPT: &str = "x.py";
const RUSTC_SOURCE_BOOTSTRAP_MANIFEST: &str = "src/bootstrap/Cargo.toml";
const RUSTC_SOURCE_CRANELIFT_MANIFEST: &str = "compiler/rustc_codegen_cranelift/Cargo.toml";
const RUSTC_SOURCE_CODEGEN_GCC_MANIFEST: &str = "compiler/rustc_codegen_gcc/Cargo.toml";
const RUSTC_SOURCE_RUSTC_DRIVER_MANIFEST: &str = "compiler/rustc_driver/Cargo.toml";
const RUSTC_SOURCE_FILESEARCH_SOURCE: &str = "compiler/rustc_session/src/filesearch.rs";
const RUSTC_SOURCE_TOOL_BUILD_SOURCE: &str = "src/bootstrap/src/core/build_steps/tool.rs";
const RUSTC_SOURCE_TOOL_BUILD_CARGO_ANCHOR_LINE: &str = "        let mut cargo = prepare_tool_cargo(";
const RUSTC_SOURCE_TOOL_BUILD_CARGO_END_LINE: &str = "        );";
const RUSTC_SOURCE_TOOL_BUILD_RLIB_SYSROOT_MARKER: &str =
    "normalizing Rust bootstrap rustc-private tool rlib lookup for static musl compiler host";
const RUSTC_SOURCE_TOOL_BUILD_RLIB_SYSROOT_ERROR: &str =
    "Rust bootstrap tool source lacks expected ToolBuild cargo construction for rustc-private rlib lookup";
const RUSTC_SOURCE_FILESEARCH_DEFAULT_SYSROOT_LINE: &str = "    from_env_args_next()";
const RUSTC_SOURCE_FILESEARCH_DYLIB_FALLBACK_LINE: &str =
    "        .unwrap_or_else(|| default_from_rustc_driver_dll().expect(\"Failed finding sysroot\"))";
const RUSTC_SOURCE_FILESEARCH_ENV_FALLBACK_LINE: &str =
    "        .or_else(|| env::var_os(\"RUSTC_SYSROOT\").map(PathBuf::from))";
const RUSTC_SOURCE_GENERATED_CONFIG_FILE: &str = "mantle-rust-build-config.toml";
const RUSTC_SOURCE_GENERATED_CARGO_HOME_DIR: &str = "cargo-home";
const RUSTC_SOURCE_TARGET_LINKER_ALIAS_DIR: &str = "rust-bootstrap-target-linker-bin";
const RUSTC_SOURCE_TARGET_LINKER_RUNTIME_DIR: &str = "rust-bootstrap-target-linker-runtime";
const RUSTC_SOURCE_TARGET_CC_VAR: &str = "MANTLE_TARGET_CC";
const RUSTC_SOURCE_TARGET_CXX_VAR: &str = "MANTLE_TARGET_CXX";
const RUSTC_SOURCE_TARGET_AR_VAR: &str = "MANTLE_TARGET_AR";
const RUSTC_SOURCE_TARGET_RANLIB_VAR: &str = "MANTLE_TARGET_RANLIB";
const RUSTC_SOURCE_TARGET_MUSL_ROOT_VAR: &str = "MANTLE_TARGET_MUSL_ROOT";
const RUSTC_SOURCE_LLVM_BUILD_CONFIG: &str = concat!(
    "build-config = { ",
    "\"LLVM_ENABLE_ZLIB\" = \"OFF\", ",
    "\"LLVM_TOOL_BUGPOINT_PASSES_BUILD\" = \"OFF\", ",
    "\"LLVM_TOOL_GOLD_BUILD\" = \"OFF\", ",
    "\"LLVM_TOOL_LLVM_SHLIB_BUILD\" = \"OFF\", ",
    "\"LLVM_TOOL_LTO_BUILD\" = \"OFF\", ",
    "\"LLVM_TOOL_REMARKS_SHLIB_BUILD\" = \"OFF\" ",
    "}\n",
);
const FIRST_STAGE_SCRIPT_FILE: &str = "run-mrustc-first-stage.sh";
const FIRST_STAGE_ARCHIVE_DIR: &str = "archives";
const FIRST_STAGE_SOURCE_DIR: &str = "sources";
const FIRST_STAGE_BUILD_DIR: &str = "build";
const GENERATED_SCRIPT_TEMP_DIR: &str = "tmp";
const FIRST_STAGE_SOURCE_ARCHIVE_EXTENSION: &str = "tar.gz";
const FIRST_STAGE_TAR_GZ_EXTENSION: &str = ".tar.gz";
const FIRST_STAGE_TGZ_EXTENSION: &str = ".tgz";
const FIRST_STAGE_MISSING_SOURCE_EXIT_CODE: i32 = 2;
const FIRST_STAGE_BUILD_FAILED_EXIT_CODE: i32 = 3;
const RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE: i32 = 4;
const FIRST_STAGE_FETCH_TIMEOUT_SECS: u64 = 600;
const FIRST_STAGE_FETCH_MAX_RETRIES: u32 = 3;
const FIRST_STAGE_FETCH_RETRY_BASE_DELAY_MS: u64 = 2_000;
const FIRST_STAGE_FETCH_MAX_MIB: u64 = 768;
const BYTES_PER_KIB: u64 = 1_024;
const BYTES_PER_MIB: u64 = BYTES_PER_KIB.saturating_mul(BYTES_PER_KIB);
const FIRST_STAGE_FETCH_MAX_BYTES: u64 = FIRST_STAGE_FETCH_MAX_MIB.saturating_mul(BYTES_PER_MIB);
const FIRST_STAGE_ARCHIVE_MAX_ENTRIES: u32 = 500_000;
const FIRST_STAGE_BUSYBOX_PATCH_SKIPPED_SECTION_COUNT: u32 = 2;
const FIRST_STAGE_MRUSTC_SOURCE_PREFIX: &str = "mrustc-";
const FIRST_STAGE_RUST_SOURCE_PREFIX: &str = "rust-";
const FIRST_STAGE_MRUSTC_BINARY: &str = "bin/mrustc";
const FIRST_STAGE_MINICARGO_BINARY: &str = "bin/minicargo";
const FIRST_STAGE_TRANSLATED_RUSTC_BINARY: &str = "output/rustc";
const FIRST_STAGE_TRANSLATED_CARGO_BINARY: &str = "output/cargo";
const FIRST_STAGE_RUN_RUSTC_DIR: &str = "run_rustc";
const FIRST_STAGE_PREFIX_DIR: &str = "run_rustc/output/prefix";
const FIRST_STAGE_PREFIX_RUSTC_BINARY: &str = "run_rustc/output/prefix/bin/rustc";
const FIRST_STAGE_PREFIX_CARGO_BINARY: &str = "run_rustc/output/prefix/bin/cargo";
const FIRST_STAGE_MINICARGO_MAKEFILE: &str = "minicargo.mk";
const FIRST_STAGE_MAKEFILE: &str = "Makefile";
const FIRST_STAGE_WORKSPACE_BOUNDARY_FILE: &str = "Cargo.toml";
const FIRST_STAGE_PROC_MACRO_WORKSPACE_MEMBER: &str = "lib/libproc_macro";
const FIRST_STAGE_MINICARGO_WORKSPACE_RESOLVER: &str = "2";
const FIRST_STAGE_MAKE_PROGRAM: &str = "make";
const FIRST_STAGE_MAKE_PARALLEL_ARG: &str = "-j \"$PARLEVEL\"";
const FIRST_STAGE_COPY_PROGRAM: &str = "cp";
const FIRST_STAGE_PKG_CONFIG_PROGRAM: &str = "pkg-config";
const FIRST_STAGE_CMAKE_PROGRAM: &str = "cmake";
const FULL_SOURCE_PERL_LIBRARY_RELATIVE_PATH: &str = "lib/5.10.1";
const FIRST_STAGE_CC_PROGRAM: &str = "cc";
const FIRST_STAGE_CXX_PROGRAM: &str = "c++";
const FIRST_STAGE_MUSL_TRIPLE: &str = "x86_64-unknown-linux-musl";
const FIRST_STAGE_SOURCE_ROOT_MUSL_PREFIX: &str = "x86_64-linux-musl";
const FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_VAR: &str = "MANTLE_TARGET_TOOLCHAIN_ROOT";
const FIRST_STAGE_SOURCE_ROOT_VAR: &str = "SOURCE_ROOT";
const FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_GCC_MISSING: &str = "source-root musl target gcc missing under root bin";
const FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_INCOMPLETE: &str = "source-root musl target toolchain root is incomplete";
const FIRST_STAGE_TARGET_CC_PROGRAM: &str = "x86_64-unknown-linux-musl-gcc";
const FIRST_STAGE_TARGET_CXX_PROGRAM: &str = "x86_64-unknown-linux-musl-g++";
const FIRST_STAGE_TARGET_AR_PROGRAM: &str = "x86_64-unknown-linux-musl-ar";
const FIRST_STAGE_TARGET_RANLIB_PROGRAM: &str = "x86_64-unknown-linux-musl-ranlib";
const FIRST_STAGE_TARGET_MUSL_TOOL_PREFIXES: &[&str] = &[FIRST_STAGE_MUSL_TRIPLE, FIRST_STAGE_SOURCE_ROOT_MUSL_PREFIX];
const FIRST_STAGE_TARGET_MUSL_MACHINE_ALIASES: &[&str] = FIRST_STAGE_TARGET_MUSL_TOOL_PREFIXES;
const FIRST_STAGE_TARGET_LINKER_ALIAS_DIR: &str = "target-linker-bin";
const FIRST_STAGE_TARGET_LINKER_RUNTIME_DIR: &str = "target-linker-runtime";
const FIRST_STAGE_STATIC_MUSL_DYLIB_EXT: &str = "rlib";
const FIRST_STAGE_TARGET_OUTDIR_SUFFIX: &str = "-target";
const FIRST_STAGE_TARGET_PREFIX_S_DIR: &str = "run_rustc/output$target_outdir_suffix/prefix-s";
const FIRST_STAGE_PROC_MACRO_RUNTIME_DIR: &str = "lib/mantle-runtime";
const FIRST_STAGE_PROC_MACRO_RUNTIME_LOADER_RELATIVE_PATH: &str = "lib/mantle-runtime/libc.so";
const FIRST_STAGE_RUSTC_DRIVER_MANIFEST_SUFFIX: &str = "compiler/rustc_driver/Cargo.toml";
const FIRST_STAGE_RUSTC_CONFIG_SOURCE: &str = "rustc-${RUSTC_VERSION}-src/compiler/rustc_session/src/config.rs";
const FIRST_STAGE_RUSTC_CONFIG_SYSROOT_ORIGINAL_LINE: &str =
    "        Sysroot { explicit, default: filesearch::default_sysroot() }";
const FIRST_STAGE_RUSTC_CONFIG_SYSROOT_REPLACEMENT_LINE_1: &str = "        match explicit {";
const FIRST_STAGE_RUSTC_CONFIG_SYSROOT_REPLACEMENT_LINE_2: &str =
    "            Some(explicit) => Sysroot { default: explicit.clone(), explicit: Some(explicit) },";
const FIRST_STAGE_RUSTC_CONFIG_SYSROOT_REPLACEMENT_LINE_3: &str =
    "            None => Sysroot { explicit: None, default: filesearch::default_sysroot() },";
const FIRST_STAGE_RUSTC_CONFIG_SYSROOT_REPLACEMENT_LINE_4: &str = "        }";
const FIRST_STAGE_RUSTC_DRIVER_MANIFEST: &str = "rustc-${RUSTC_VERSION}-src/compiler/rustc_driver/Cargo.toml";
const FIRST_STAGE_RUSTC_DRIVER_DYLIB_CRATE_TYPE_LINE: &str = "crate-type = [\"dylib\"]";
const FIRST_STAGE_RUSTC_DRIVER_RLIB_CRATE_TYPE_LINE: &str = "crate-type = [\"rlib\"]";
const FIRST_STAGE_MINICARGO_BUILD_SOURCE: &str = "tools/minicargo/build.cpp";
const FIRST_STAGE_MINICARGO_OUT_DIR_ORIGINAL_LINE: &str =
    "    auto out_dir = parent.get_output_dir(m_is_for_host).to_absolute() / parent.get_build_script_out(m_manifest);";
const FIRST_STAGE_MINICARGO_OUT_DIR_PATCH_MARKER: &str = "    if( m_manifest.build_script() != \"\" ) {";
const FIRST_STAGE_MINICARGO_OUT_DIR_PATCH_LINE: &str =
    "        out_dir = parent.get_output_dir(true).to_absolute() / parent.get_build_script_out(m_manifest);";
const FIRST_STAGE_MINICARGO_RUSTC_FORCE_UNSTABLE_LINE: &str = "        args.push_back(\"force-unstable-if-unmarked\");";
const FIRST_STAGE_MINICARGO_RUSTC_THREADS_MARKER_LINE: &str =
    "        // Mantle: keep static musl first-stage rustc single-threaded.";
const FIRST_STAGE_MINICARGO_RUSTC_THREADS_FLAG_LINE: &str = "        args.push_back(\"-Z\");";
const FIRST_STAGE_MINICARGO_RUSTC_THREADS_VALUE_LINE: &str = "        args.push_back(\"threads=1\");";
const FIRST_STAGE_MINICARGO_MAKEFILE_LLVM_BACKTRACE_ORIGINAL_LINE: &str =
    "LLVM_CMAKE_OPTS += LLVM_ENABLE_ZLIB=OFF LLVM_ENABLE_TERMINFO=OFF LLVM_ENABLE_LIBEDIT=OFF WITH_POLLY=OFF";
const FIRST_STAGE_MINICARGO_MAKEFILE_LLVM_BACKTRACE_PATCHED_LINE: &str = "LLVM_CMAKE_OPTS += LLVM_ENABLE_ZLIB=OFF LLVM_ENABLE_ZSTD=OFF LLVM_ENABLE_TERMINFO=OFF LLVM_ENABLE_LIBEDIT=OFF WITH_POLLY=OFF LLVM_ENABLE_BACKTRACES=OFF CMAKE_DISABLE_FIND_PACKAGE_Backtrace=ON CMAKE_DISABLE_FIND_PACKAGE_zstd=ON LLVM_TOOL_LTO_BUILD=OFF LLVM_BUILD_TOOLS=OFF";
const FIRST_STAGE_MINICARGO_MAKEFILE_LLVM_CONFIG_BUILD_ORIGINAL_LINE: &str =
    "\t$Vcd $(RUSTCSRC)build && $(MAKE) -j $(PARLEVEL)";
const FIRST_STAGE_MINICARGO_MAKEFILE_LLVM_CONFIG_BUILD_PATCHED_PREFIX: &str =
    "\t$Vcd $(RUSTCSRC)build && $(MAKE) -j $(PARLEVEL) llvm-headers vt_gen llvm-config";
const FIRST_STAGE_MINICARGO_MAKEFILE_LLVM_STATIC_ARCHIVE_TARGETS: &str = "\
LLVMBinaryFormat LLVMMC LLVMAArch64Info LLVMBitstreamReader LLVMRemarks LLVMCore \
LLVMAArch64Utils LLVMCodeGenTypes LLVMAArch64Desc LLVMBitReader LLVMAsmParser \
LLVMIRReader LLVMMCParser LLVMTextAPI LLVMObject LLVMDebugInfoDWARF \
LLVMDebugInfoCodeView LLVMDebugInfoMSF LLVMDebugInfoPDB LLVMDebugInfoBTF \
LLVMSymbolize LLVMProfileData LLVMAnalysis LLVMBitWriter LLVMCGData \
LLVMTransformUtils LLVMObjCARCOpts LLVMAggressiveInstCombine LLVMInstCombine \
LLVMScalarOpts LLVMTarget LLVMCodeGen LLVMAsmPrinter LLVMCFGuard \
LLVMSelectionDAG LLVMGlobalISel LLVMSandboxIR LLVMVectorize LLVMAArch64CodeGen \
LLVMAArch64AsmParser LLVMMCDisassembler LLVMAArch64Disassembler LLVMARMInfo \
LLVMARMUtils LLVMARMDesc LLVMFrontendOffloading LLVMFrontendAtomic LLVMFrontendOpenMP \
LLVMLinker LLVMInstrumentation LLVMipo LLVMARMCodeGen LLVMARMAsmParser \
LLVMARMDisassembler LLVMCoverage LLVMExtensions LLVMCoroutines LLVMHipStdPar \
LLVMIRPrinter LLVMPasses LLVMLTO LLVMX86Info LLVMX86Desc LLVMX86CodeGen \
LLVMX86AsmParser LLVMX86Disassembler LLVMMCA LLVMX86TargetMCA";
const FIRST_STAGE_RUN_RUSTC_LD_LIBRARY_PATH_LINE: &str = "RUSTC_ENV_VARS += LD_LIBRARY_PATH=$(abspath $(LIBDIR))";
const FIRST_STAGE_RUN_RUSTC_RUNTIME_LD_LIBRARY_PATH_TEMPLATE: &str =
    "RUSTC_ENV_VARS += LD_LIBRARY_PATH=$target_runtime_dir:\\$(abspath \\$(PREFIX_2)lib):\\$(abspath \\$(LIBDIR))";
const FIRST_STAGE_RUN_RUSTC_STAGE2_ENV_LINE: &str = "CARGO_ENV_STAGE2_STD := CARGO_TARGET_DIR=$(OUTDIR)build-std2 RUSTC=$(abspath rustc_proxy.sh) PROXY_RUSTC=$(abspath $(BINDIR_2)rustc) PROXY_MRUSTC=$(abspath $(BINDIR_S)rustc) $(CARGO_ENV)";
const FIRST_STAGE_RUN_RUSTC_STAGE2_RUNTIME_ENV_LINE: &str = "CARGO_ENV_STAGE2_STD := $(RUSTC_ENV_VARS) CARGO_TARGET_DIR=$(OUTDIR)build-std2 RUSTC=$(abspath rustc_proxy.sh) PROXY_RUSTC=$(abspath $(BINDIR_2)rustc) PROXY_MRUSTC=$(abspath $(BINDIR_S)rustc) $(CARGO_ENV)";
const FIRST_STAGE_RUN_RUSTC_FINAL_ENV_LINE: &str = "CARGO_ENV_RUSTC := CARGO_TARGET_DIR=$(OUTDIR)build-rustc RUSTC=$(abspath rustc_proxy.sh) PROXY_RUSTC=$(abspath $(BINDIR_2)rustc) PROXY_MRUSTC=$(abspath $(BINDIR_S)rustc) $(CARGO_ENV)";
const FIRST_STAGE_RUN_RUSTC_FINAL_PREFIX2_ENV_LINE: &str = "CARGO_ENV_RUSTC := CARGO_TARGET_DIR=$(OUTDIR)build-rustc RUSTC=$(abspath rustc_proxy.sh) PROXY_RUSTC=$(abspath $(BINDIR_2)rustc) PROXY_MRUSTC=$(abspath $(BINDIR_2)rustc) $(CARGO_ENV)";
const FIRST_STAGE_RUN_RUSTC_CARGO_BUILD_LINE: &str = "\t$VTMPDIR=$(abspath $(PREFIX)tmp) $(CARGO_ENV_RUSTC) $(BINDIR_S)cargo build $(CARGO_FLAGS) --manifest-path $(RUST_SRC_CARGO)Cargo.toml";
const FIRST_STAGE_RUN_RUSTC_CARGO_BUILD_ALL_STATIC_LINE: &str = "\t$VTMPDIR=$(abspath $(PREFIX)tmp) $(CARGO_ENV_RUSTC) $(BINDIR_S)cargo build $(CARGO_FLAGS) --manifest-path $(RUST_SRC_CARGO)Cargo.toml --features all-static";
const FIRST_STAGE_RUN_RUSTC_STAGE1_RUSTC_RULE_LINE: &str = "$(BINDIR_S)rustc: ../output$(OUTDIR_SUF)/rustc";
const FIRST_STAGE_RUN_RUSTC_STAGE2_RUSTC_RULE_LINE: &str = "$(BINDIR_2)rustc: ../output$(OUTDIR_SUF)/rustc";
const FIRST_STAGE_RUN_RUSTC_COPY_PREREQ_LINE: &str = "\tcp $< $@";
const FIRST_STAGE_RUN_RUSTC_STAGE_SYSROOT_SYMLINK_LINE: &str = "\tln -sf \"$(abspath $<)\" \"$@.bin\"";
const FIRST_STAGE_RUN_RUSTC_STAGE1_SYSROOT_WRAPPER_LINE: &str =
    "\tprintf '#!/bin/sh\\nexec \"$$0.bin\" --sysroot \"$(abspath $(PREFIX_S))\" \"$$@\"\\n' >$@";
const FIRST_STAGE_RUN_RUSTC_STAGE2_SYSROOT_WRAPPER_LINE: &str =
    "\tprintf '#!/bin/sh\\nexec \"$$0.bin\" --sysroot \"$(abspath $(PREFIX_2))\" \"$$@\"\\n' >$@";
const FIRST_STAGE_RUN_RUSTC_CHMOD_LINE: &str = "\tchmod +x $@";
const FIRST_STAGE_RUN_RUSTC_FINAL_WRAPPER_LINE: &str = "\t$Vprintf '#!/bin/sh\\nd=$$(dirname $$0)\\nLD_LIBRARY_PATH=\"$(abspath $(OUTDIR)prefix/lib):$(abspath $(LIBDIR))\" $$d/rustc_binary \"$$@\"' >$@";
const FIRST_STAGE_RUN_RUSTC_FINAL_SYSROOT_SYMLINK_LINE: &str = "\t$Vln -sf rustc_binary $(BINDIR)rustc_binary.sysroot";
const FIRST_STAGE_RUN_RUSTC_FINAL_SYSROOT_WRAPPER_LINE: &str = "\t$Vprintf '#!/bin/sh\\nd=$$(dirname $$0)\\nLD_LIBRARY_PATH=\"$(abspath $(OUTDIR)prefix/lib):$(abspath $(LIBDIR))\" $$d/rustc_binary.sysroot --sysroot \"$$d/..\" \"$$@\"' >$@";
const FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT: &str = "libc.so";
const FIRST_STAGE_TARGET_MUSL_LIBGCC_SHARED_OBJECT: &str = "libgcc_s.so";
const FIRST_STAGE_TARGET_MUSL_LIBGCC_VERSIONED_SHARED_OBJECT: &str = "libgcc_s.so.1";
const FIRST_STAGE_TARGET_MUSL_LIBSTDCXX_STATIC_ARCHIVE: &str = "libstdc++.a";
const REQUIRED_DYNAMIC_RUNTIME_SHARED_OBJECTS: &[&str] = &[FIRST_STAGE_TARGET_MUSL_LIBGCC_VERSIONED_SHARED_OBJECT];
const OPTIONAL_DYNAMIC_RUNTIME_SHARED_OBJECTS: &[&str] = &[FIRST_STAGE_TARGET_MUSL_LIBGCC_SHARED_OBJECT];
const FIRST_STAGE_TARGET_MUSL_LIBATOMIC_STATIC_ARCHIVE: &str = "libatomic.a";
const FIRST_STAGE_TARGET_MUSL_LIBATOMIC_SHIM_SOURCE: &str = "mantle-libatomic-shim.c";
const FIRST_STAGE_TARGET_MUSL_LIBATOMIC_SHIM_OBJECT: &str = "mantle-libatomic-shim.o";
const FIRST_STAGE_TARGET_MUSL_TLS_KEY_CAPACITY: u32 = 4_096;
const FIRST_STAGE_TARGET_MUSL_PTHREAD_TLS_WRAP_FLAGS: &str = "-Wl,--wrap=pthread_key_create -Wl,--wrap=pthread_key_delete -Wl,--wrap=pthread_getspecific -Wl,--wrap=pthread_setspecific";
const FIRST_STAGE_TARGET_NIX_CC_WRAPPER_HOST_ROLE_VAR: &str = "NIX_CC_WRAPPER_TARGET_HOST_x86_64_unknown_linux_musl";
const FIRST_STAGE_TARGET_NIX_SUPPORT_DIR: &str = "nix-support";
const FIRST_STAGE_TARGET_NIX_ORIG_LIBC_FILE: &str = "orig-libc";
const FIRST_STAGE_TARGET_NIX_ORIG_CC_FILE: &str = "orig-cc";
const FIRST_STAGE_TARGET_LARGEFILE64_FEATURE_DEFINE: &str = "_LARGEFILE64_SOURCE";
const FIRST_STAGE_TARGET_NO_ASYNC_UNWIND_TABLES_FLAG: &str = "-fno-asynchronous-unwind-tables";
const FIRST_STAGE_TARGET_MRUSTC_CC_ENV_VAR: &str = "CC_x86_64_linux_musl";
const FIRST_STAGE_TARGET_CARGO_CC_ENV_VAR: &str = "CC_x86_64_unknown_linux_musl";
const FIRST_STAGE_TARGET_CARGO_CXX_ENV_VAR: &str = "CXX_x86_64_unknown_linux_musl";
const FIRST_STAGE_TARGET_CARGO_AR_ENV_VAR: &str = "AR_x86_64_unknown_linux_musl";
const FIRST_STAGE_TARGET_CARGO_RANLIB_ENV_VAR: &str = "RANLIB_x86_64_unknown_linux_musl";
const FIRST_STAGE_TARGET_MUSL_LFS_COMPAT_SOURCE: &str = "musl-lfs-compat.c";
const FIRST_STAGE_TARGET_MUSL_LFS_COMPAT_OBJECT: &str = "musl-lfs-compat.o";
const FIRST_STAGE_TARGET_MUSL_DYNAMIC_PIE_CRT_OBJECT: &str = "Scrt1.o";
const FIRST_STAGE_HOST_GNU_TRIPLE: &str = "x86_64-unknown-linux-gnu";
const FIRST_STAGE_CXXFLAGS: &str = "-g0 -O2 -D_LIBCPP_HARDENING_MODE=_LIBCPP_HARDENING_MODE_NONE";
const FIRST_STAGE_MAKE_FALLBACK_GLOB: &str = "/nix/store/*-gnumake-*/bin/make /nix/store/*-gnumake-static-*/bin/make";
const FIRST_STAGE_CMAKE_FALLBACK_GLOB: &str = "/nix/store/*-cmake-*/bin/cmake /nix/store/*-cmake-minimal-*/bin/cmake";
const FIRST_STAGE_GCC_FALLBACK_GLOB: &str =
    "/nix/store/*-bootstrap-stage*-gcc-wrapper-*/bin/g++ /nix/store/*-gcc-wrapper-*/bin/g++";
const FIRST_STAGE_TARGET_MUSL_GCC_FALLBACK_GLOB: &str =
    "/nix/store/*-x86_64-unknown-linux-musl-gcc-wrapper-*/bin/x86_64-unknown-linux-musl-gcc";
const FIRST_STAGE_ZLIB_PKG_CONFIG_FALLBACK_GLOB: &str =
    "/nix/store/*-zlib-*-dev/lib/pkgconfig /nix/store/*-libz-*-dev/lib/pkgconfig";
const FIRST_STAGE_ENV_SCRUB_VARS: &[&str] = &[
    "CARGO",
    "CARGO_BIN_NAME",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_CFG_LINUX",
    "CARGO_CFG_TARGET_ABI",
    "CARGO_CFG_TARGET_ARCH",
    "CARGO_CFG_TARGET_ENDIAN",
    "CARGO_CFG_TARGET_ENV",
    "CARGO_CFG_TARGET_FAMILY",
    "CARGO_CFG_TARGET_HAS_ATOMIC",
    "CARGO_CFG_TARGET_HAS_ATOMIC_EQUAL_ALIGNMENT",
    "CARGO_CFG_TARGET_HAS_ATOMIC_LOAD_STORE",
    "CARGO_CFG_TARGET_OS",
    "CARGO_CFG_TARGET_POINTER_WIDTH",
    "CARGO_CFG_TARGET_VENDOR",
    "CARGO_CFG_UNIX",
    "CARGO_CFG_WINDOWS",
    "CARGO_CRATE_NAME",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_HOME",
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_PKG_AUTHORS",
    "CARGO_PKG_DESCRIPTION",
    "CARGO_PKG_HOMEPAGE",
    "CARGO_PKG_LICENSE",
    "CARGO_PKG_LICENSE_FILE",
    "CARGO_PKG_NAME",
    "CARGO_PKG_README",
    "CARGO_PKG_REPOSITORY",
    "CARGO_PKG_RUST_VERSION",
    "CARGO_PKG_VERSION",
    "CARGO_PKG_VERSION_MAJOR",
    "CARGO_PKG_VERSION_MINOR",
    "CARGO_PKG_VERSION_PATCH",
    "CARGO_PKG_VERSION_PRE",
    "CARGO_PRIMARY_PACKAGE",
    "CARGO_TARGET_DIR",
    "DEBUG",
    "HOST",
    "MANTLE_RUST_CACHE_POLICY",
    "MANTLE_RUSTC_MANIFEST",
    "MANTLE_RUSTC_MANIFEST_DIR",
    "MANTLE_RUSTC_MANIFEST_REF",
    "MRUSTC_LIBDIR",
    "NUM_JOBS",
    "OPT_LEVEL",
    "OUT_DIR",
    "PROFILE",
    "RUSTC",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTC_WRAPPER",
    "RUSTDOC",
    "RUSTFLAGS",
    "TARGET",
];
const PROVIDER_RUSTC_RELATIVE_PATH: &str = "bin/rustc";
const PROVIDER_CARGO_RELATIVE_PATH: &str = "bin/cargo";
const PROVIDER_RUSTDOC_RELATIVE_PATH: &str = "bin/rustdoc";
const PROVIDER_DYNAMIC_TOOL_BINARY_SUFFIX: &str = ".dynamic";
const PROVIDER_DYNAMIC_TOOL_RUNTIME_MISSING_EXIT_CODE: i32 = 1;
const PROVIDER_MRUSTC_RUSTC_BINARY_RELATIVE_PATH: &str = "bin/rustc_binary";
const PROVIDER_MRUSTC_RUSTC_BINARY_BASENAME: &str = "rustc_binary";
const PROVIDER_MRUSTC_RUSTC_SYSROOT_BINARY_RELATIVE_PATH: &str = "bin/rustc_binary.sysroot";
const PROVIDER_MRUSTC_RUSTC_SYSROOT_BINARY_BASENAME: &str = "rustc_binary.sysroot";
const PROVIDER_RUSTLIB_PREFIX: &str = "lib/rustlib";
const MRUSTC_RUSTC_WRAPPER_DIRNAME_MARKER: &str = "dirname $0";
const MRUSTC_RUSTC_WRAPPER_BINARY_MARKER: &str = "rustc_binary";
const REQUIRED_FIRST_STAGE_OUTPUT_ROLES: [RustProviderRole; 4] = [
    RustProviderRole::Rustc,
    RustProviderRole::Cargo,
    RustProviderRole::HostRustlib,
    RustProviderRole::TargetRustlib,
];
const REQUIRED_RUSTC_STAGE1_OUTPUT_ROLES: [RustProviderRole; 4] = [
    RustProviderRole::Rustc,
    RustProviderRole::Cargo,
    RustProviderRole::HostRustlib,
    RustProviderRole::TargetRustlib,
];
const REQUIRED_RUSTC_FINAL_STAGE_OUTPUT_ROLES: [RustProviderRole; 6] = [
    RustProviderRole::Rustc,
    RustProviderRole::Cargo,
    RustProviderRole::Rustdoc,
    RustProviderRole::HostRustlib,
    RustProviderRole::TargetRustlib,
    RustProviderRole::ProviderReceipt,
];
const REQUIRED_RUSTC_FINAL_BUILD_OUTPUT_ROLES: [RustProviderRole; 5] = [
    RustProviderRole::Rustc,
    RustProviderRole::Cargo,
    RustProviderRole::Rustdoc,
    RustProviderRole::HostRustlib,
    RustProviderRole::TargetRustlib,
];
const FIRST_STAGE_PROVIDER_RECEIPT_ARTIFACT_COUNT: usize = 1;
const RUSTC_STAGE1_PROVIDER_RECEIPT_ARTIFACT_COUNT: usize = 1;
const RUSTC_FINAL_PROVIDER_RECEIPT_ARTIFACT_COUNT: usize = 1;
const SMOKE_OUTPUT_CAPTURE_BYTES: usize = 16_384;
const SMOKE_SOURCE_FILE: &str = "mantle-rust-provider-smoke.rs";
const SMOKE_OUTPUT_FILE: &str = "libmantle_rust_provider_smoke.rlib";
const SMOKE_CRATE_NAME: &str = "mantle_rust_provider_smoke";
const SMOKE_RETURN_CODE: u32 = 42;
const SMOKE_EVIDENCE_SCHEMA: &str = "mantle-rust-source-provider-smoke-evidence-v1";
const SMOKE_EVIDENCE_SUMMARY_FILE: &str = "smoke.json";
const SMOKE_EVIDENCE_STDOUT_FILE: &str = "smoke-stdout.txt";
const SMOKE_EVIDENCE_STDERR_FILE: &str = "smoke-stderr.txt";
const SMOKE_EVIDENCE_SOURCE_FILE: &str = "smoke-source.rs";
const SMOKE_EVIDENCE_OUTPUT_FILE: &str = "smoke-output.rlib";
const SMOKE_EVIDENCE_METADATA_FILE: &str = "provider-metadata.json";
const RUST_PROVIDER_ARTIFACT_TEXT_PROBE_BYTES: usize = 4_096;
const RUST_PROVIDER_ARTIFACT_MARKER_SCAN_BYTES: usize = 65_536;

#[derive(Debug, Clone)]
pub(crate) struct RustSourceProviderMaterialization {
    pub(crate) output_path: PathBuf,
    pub(crate) recipe_digest_blake3: String,
    pub(crate) metadata_path: PathBuf,
    pub(crate) metadata_digest_blake3: String,
}

#[derive(Debug, Clone)]
pub(crate) struct RustSourceProviderDirectoryValidation {
    pub(crate) metadata_path: PathBuf,
    pub(crate) metadata_digest_blake3: String,
    pub(crate) metadata: RustSourceProviderMetadata,
    pub(crate) validation: RustSourceProviderValidation,
}

#[derive(Debug, Clone)]
pub(crate) struct RustSourceProviderImport {
    pub(crate) input_path: PathBuf,
    pub(crate) output_path: PathBuf,
    pub(crate) validation: RustSourceProviderDirectoryValidation,
}

#[derive(Debug, Clone)]
pub(crate) struct RustSourceProviderSmoke {
    pub(crate) provider_path: PathBuf,
    pub(crate) scratch_dir: PathBuf,
    pub(crate) rustc_path: PathBuf,
    pub(crate) source_path: PathBuf,
    pub(crate) output_path: PathBuf,
    pub(crate) output_digest_blake3: String,
    pub(crate) target_triple: String,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

#[derive(Debug, Clone)]
pub(crate) struct RustSourceProviderSmokeEvidence {
    pub(crate) evidence_dir: PathBuf,
    pub(crate) summary_path: PathBuf,
    pub(crate) stdout_path: PathBuf,
    pub(crate) stderr_path: PathBuf,
    pub(crate) source_path: PathBuf,
    pub(crate) output_path: PathBuf,
    pub(crate) metadata_path: PathBuf,
    pub(crate) output_digest_blake3: String,
    pub(crate) metadata_digest_blake3: String,
    pub(crate) policy_digest_blake3: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustSourceProviderMaterializationPlan {
    recipe_path: PathBuf,
    output_dir: PathBuf,
    scratch_dir: PathBuf,
    recipe_digest_blake3: String,
    route_plan_path: PathBuf,
    full_source_context: Option<FullSourceRustExecutionContext>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LoadedRustSourceProviderRoute {
    plan_path: PathBuf,
    plan_digest_blake3: String,
    plan: RustSourceProviderBootstrapPlan,
    validation: RustSourceProviderBootstrapPlanValidation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustSourceProviderFirstStageBoundary {
    route_plan_path: PathBuf,
    route_plan_digest_blake3: String,
    route_policy_digest_blake3: String,
    stage_id: String,
    stage_kind: RustSourceProviderBootstrapStageKind,
    rust_version: String,
    host_triple: String,
    target_triple: String,
    mrustc_target_version: String,
    source_ids: Vec<String>,
    sources: Vec<RustSourceProviderBootstrapSource>,
    expected_outputs: Vec<RustSourceProviderBootstrapOutput>,
    archive_dir: PathBuf,
    source_dir: PathBuf,
    build_dir: PathBuf,
    output_dir: PathBuf,
    plan_path: PathBuf,
    sources_manifest_path: PathBuf,
    build_manifest_path: PathBuf,
    build_log_path: PathBuf,
    provider_candidate_dir: PathBuf,
    provider_candidate_manifest_path: PathBuf,
    provider_candidate_smoke_dir: PathBuf,
    provider_candidate_smoke_work_dir: PathBuf,
    script_path: PathBuf,
    full_source_context: Option<FullSourceRustExecutionContext>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustSourceProviderRustcStageBoundary {
    route_plan_path: PathBuf,
    route_plan_digest_blake3: String,
    route_policy_digest_blake3: String,
    stage_id: String,
    stage_kind: RustSourceProviderBootstrapStageKind,
    bootstrap_stage_id: String,
    rust_version: String,
    host_triple: String,
    target_triple: String,
    source_ids: Vec<String>,
    sources: Vec<RustSourceProviderBootstrapSource>,
    expected_outputs: Vec<RustSourceProviderBootstrapOutput>,
    bootstrap_provider_candidate_dir: PathBuf,
    bootstrap_provider_metadata_digest_blake3: String,
    bootstrap_provider_policy_digest_blake3: String,
    archive_dir: PathBuf,
    source_dir: PathBuf,
    build_dir: PathBuf,
    stage_output_dir: PathBuf,
    output_dir: PathBuf,
    plan_path: PathBuf,
    sources_manifest_path: PathBuf,
    build_manifest_path: PathBuf,
    build_log_path: PathBuf,
    script_path: PathBuf,
    provider_candidate_dir: PathBuf,
    provider_candidate_manifest_path: PathBuf,
    provider_candidate_smoke_dir: PathBuf,
    provider_candidate_smoke_work_dir: PathBuf,
    full_source_context: Option<FullSourceRustExecutionContext>,
}

type RustSourceProviderRustcStage1Boundary = RustSourceProviderRustcStageBoundary;
type RustSourceProviderRustcFinalBoundary = RustSourceProviderRustcStageBoundary;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct RustSourceProviderFirstStageSourceAcquisition {
    id: String,
    url: String,
    source_policy: String,
    source_input_path: Option<PathBuf>,
    archive_path: PathBuf,
    archive_sha256_hex: String,
    extracted_path: PathBuf,
    extracted_digest_blake3: String,
    archive_entry_count: u32,
}

#[derive(Debug)]
struct RustSourceProviderSourceBytes {
    bytes: Vec<u8>,
    source_policy: &'static str,
    source_input_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct RustSourceProviderFirstStageBuild {
    stage_id: String,
    plan_digest_blake3: String,
    script_path: PathBuf,
    script_digest_blake3: String,
    parallel_job_count: u32,
    log_path: PathBuf,
    mrustc_path: PathBuf,
    mrustc_digest_blake3: String,
    minicargo_path: PathBuf,
    minicargo_digest_blake3: String,
    translated_rustc_path: PathBuf,
    translated_rustc_digest_blake3: String,
    translated_cargo_path: PathBuf,
    translated_cargo_digest_blake3: String,
    prefix_path: PathBuf,
    prefix_digest_blake3: String,
    prefix_rustlib_path: PathBuf,
    prefix_rustlib_digest_blake3: String,
    target_prefix_rustlib_path: PathBuf,
    target_prefix_rustlib_digest_blake3: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct RustSourceProviderFirstStageProviderCandidate {
    stage_id: String,
    candidate_dir: PathBuf,
    metadata_path: PathBuf,
    metadata_digest_blake3: String,
    policy_digest_blake3: String,
    artifact_count: usize,
    source_count: usize,
    receipt_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustSourceProviderBootstrapProviderCandidate {
    stage_id: String,
    candidate_dir: PathBuf,
    metadata_digest_blake3: String,
    policy_digest_blake3: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RustcStage1ScratchLayout {
    TopLevel,
    Scoped,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct RustSourceProviderRustcStage1Build {
    stage_id: String,
    plan_digest_blake3: String,
    script_path: PathBuf,
    script_digest_blake3: String,
    parallel_job_count: u32,
    log_path: PathBuf,
    stage_output_dir: PathBuf,
    stage_output_digest_blake3: String,
    rustc_path: PathBuf,
    rustc_digest_blake3: String,
    cargo_path: PathBuf,
    cargo_digest_blake3: String,
    host_rustlib_path: PathBuf,
    host_rustlib_digest_blake3: String,
    target_rustlib_path: PathBuf,
    target_rustlib_digest_blake3: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct RustSourceProviderRustcStage1ProviderCandidate {
    stage_id: String,
    candidate_dir: PathBuf,
    metadata_path: PathBuf,
    metadata_digest_blake3: String,
    policy_digest_blake3: String,
    artifact_count: usize,
    source_count: usize,
    receipt_count: usize,
}

#[derive(Debug, Clone)]
struct RustSourceProviderRustcStage1ProviderCandidateRun {
    boundary: RustSourceProviderRustcStage1Boundary,
    candidate: RustSourceProviderRustcStage1ProviderCandidate,
    smoke: RustSourceProviderSmokeEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct RustSourceProviderRustcFinalBuild {
    stage_id: String,
    plan_digest_blake3: String,
    script_path: PathBuf,
    script_digest_blake3: String,
    parallel_job_count: u32,
    log_path: PathBuf,
    stage_output_dir: PathBuf,
    stage_output_digest_blake3: String,
    rustc_path: PathBuf,
    rustc_digest_blake3: String,
    cargo_path: PathBuf,
    cargo_digest_blake3: String,
    rustdoc_path: PathBuf,
    rustdoc_digest_blake3: String,
    host_rustlib_path: PathBuf,
    host_rustlib_digest_blake3: String,
    target_rustlib_path: PathBuf,
    target_rustlib_digest_blake3: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct RustSourceProviderRustcFinalProviderCandidate {
    stage_id: String,
    candidate_dir: PathBuf,
    metadata_path: PathBuf,
    metadata_digest_blake3: String,
    policy_digest_blake3: String,
    artifact_count: usize,
    source_count: usize,
    receipt_count: usize,
}

#[derive(Debug, Clone)]
struct RustSourceProviderRustcFinalProviderCandidateRun {
    boundary: RustSourceProviderRustcFinalBoundary,
    candidate: RustSourceProviderRustcFinalProviderCandidate,
    smoke: RustSourceProviderSmokeEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustSourceProviderFirstStageBuildSources {
    mrustc_id: String,
    rust_id: String,
    mrustc_path: PathBuf,
    rust_path: PathBuf,
    mrustc_archive_path: PathBuf,
    rust_archive_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustSourceProviderSmokePlan {
    provider_dir: PathBuf,
    scratch_dir: PathBuf,
    rustc_path: PathBuf,
    source_path: PathBuf,
    output_path: PathBuf,
    target_triple: String,
}

#[derive(Debug)]
pub(crate) struct RustSourceProviderBlocked {
    recipe_path: PathBuf,
    recipe_digest_blake3: String,
    route_plan_path: Option<PathBuf>,
    route_plan_digest_blake3: Option<String>,
    first_stage_id: Option<String>,
    first_stage_script_path: Option<PathBuf>,
    final_candidate_stage_id: Option<String>,
    final_candidate_dir: Option<PathBuf>,
    final_candidate_manifest_path: Option<PathBuf>,
    final_candidate_metadata_digest_blake3: Option<String>,
    final_candidate_smoke_summary_path: Option<PathBuf>,
    reason: &'static str,
}

#[derive(Debug)]
pub(crate) enum RustSourceProviderError {
    Read(String),
    Parse(String),
    Validate(String),
    MissingArtifact(String),
    Digest(String),
    Fetch(String),
    Extract(String),
    Build(String),
    Copy(String),
    Smoke(String),
    Blocked(Box<RustSourceProviderBlocked>),
}

impl std::fmt::Display for RustSourceProviderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(message) => write!(formatter, "read: {message}"),
            Self::Parse(message) => write!(formatter, "parse: {message}"),
            Self::Validate(message) => write!(formatter, "validate: {message}"),
            Self::MissingArtifact(message) => write!(formatter, "missing artifact: {message}"),
            Self::Digest(message) => write!(formatter, "digest: {message}"),
            Self::Fetch(message) => write!(formatter, "fetch: {message}"),
            Self::Extract(message) => write!(formatter, "extract: {message}"),
            Self::Build(message) => write!(formatter, "build: {message}"),
            Self::Copy(message) => write!(formatter, "copy: {message}"),
            Self::Smoke(message) => write!(formatter, "smoke: {message}"),
            Self::Blocked(details) => {
                let RustSourceProviderBlocked {
                    recipe_path,
                    recipe_digest_blake3,
                    route_plan_path,
                    route_plan_digest_blake3,
                    first_stage_id,
                    first_stage_script_path,
                    final_candidate_stage_id,
                    final_candidate_dir,
                    final_candidate_manifest_path,
                    final_candidate_metadata_digest_blake3,
                    final_candidate_smoke_summary_path,
                    reason,
                } = details.as_ref();
                write!(
                    formatter,
                    "{reason}; recipe={} recipe_digest_blake3={recipe_digest_blake3}",
                    recipe_path.display()
                )?;
                if let Some(route_plan_path) = route_plan_path {
                    write!(formatter, " route_plan={}", route_plan_path.display())?;
                }
                if let Some(route_plan_digest_blake3) = route_plan_digest_blake3 {
                    write!(formatter, " route_plan_digest_blake3={route_plan_digest_blake3}")?;
                }
                if let Some(first_stage_id) = first_stage_id {
                    write!(formatter, " first_stage_id={first_stage_id}")?;
                }
                if let Some(first_stage_script_path) = first_stage_script_path {
                    write!(formatter, " first_stage_script={}", first_stage_script_path.display())?;
                }
                if let Some(final_candidate_stage_id) = final_candidate_stage_id {
                    write!(formatter, " final_candidate_stage_id={final_candidate_stage_id}")?;
                }
                if let Some(final_candidate_dir) = final_candidate_dir {
                    write!(formatter, " final_candidate_dir={}", final_candidate_dir.display())?;
                }
                if let Some(final_candidate_manifest_path) = final_candidate_manifest_path {
                    write!(formatter, " final_candidate_manifest={}", final_candidate_manifest_path.display())?;
                }
                if let Some(final_candidate_metadata_digest_blake3) = final_candidate_metadata_digest_blake3 {
                    write!(
                        formatter,
                        " final_candidate_metadata_digest_blake3={final_candidate_metadata_digest_blake3}"
                    )?;
                }
                if let Some(final_candidate_smoke_summary_path) = final_candidate_smoke_summary_path {
                    write!(
                        formatter,
                        " final_candidate_smoke_summary={}",
                        final_candidate_smoke_summary_path.display()
                    )?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for RustSourceProviderError {}

fn verify_optional_full_source_binding(
    output_path: &Path,
    publication: Option<&crate::full_source_rust_binding_shell::FullSourceRustBindingPublication>,
) -> Result<(), RustSourceProviderError> {
    let Some(publication) = publication else {
        return Ok(());
    };
    if let Err(error) = verify_materialized_full_source_binding(output_path, publication) {
        cleanup_failed_output(output_path);
        return Err(error);
    }
    assert!(output_path.is_absolute());
    assert!(!publication.content_digest_blake3.is_empty());
    Ok(())
}

pub(crate) fn materialize_rust_source_provider(
    recipe_path: &Path,
    output_dir: &Path,
    scratch_dir: &Path,
    verbose: bool,
) -> Result<RustSourceProviderMaterialization, RustSourceProviderError> {
    materialize_rust_source_provider_internal(recipe_path, None, None, None, None, output_dir, scratch_dir, verbose)
}

pub(crate) fn materialize_rust_source_provider_with_route_plan(
    recipe_path: &Path,
    route_plan_path: Option<&Path>,
    output_dir: &Path,
    scratch_dir: &Path,
    verbose: bool,
) -> Result<RustSourceProviderMaterialization, RustSourceProviderError> {
    materialize_rust_source_provider_internal(
        recipe_path,
        route_plan_path,
        None,
        None,
        None,
        output_dir,
        scratch_dir,
        verbose,
    )
}

pub(crate) fn materialize_full_source_bound_rust_provider_with_route_plan(
    recipe_path: &Path,
    route_plan_path: Option<&Path>,
    admission_report_path: &Path,
    host_tool_manifest_path: &Path,
    rust_source_archive_dir: &Path,
    output_dir: &Path,
    scratch_dir: &Path,
    verbose: bool,
) -> Result<RustSourceProviderMaterialization, RustSourceProviderError> {
    materialize_rust_source_provider_internal(
        recipe_path,
        route_plan_path,
        Some(admission_report_path),
        Some(host_tool_manifest_path),
        Some(rust_source_archive_dir),
        output_dir,
        scratch_dir,
        verbose,
    )
}

fn materialize_rust_source_provider_internal(
    recipe_path: &Path,
    route_plan_path: Option<&Path>,
    admission_report_path: Option<&Path>,
    host_tool_manifest_path: Option<&Path>,
    rust_source_archive_dir: Option<&Path>,
    output_dir: &Path,
    scratch_dir: &Path,
    verbose: bool,
) -> Result<RustSourceProviderMaterialization, RustSourceProviderError> {
    let full_source_context = match (admission_report_path, host_tool_manifest_path, rust_source_archive_dir) {
        (Some(admission), Some(host_tools), Some(source_archives)) => {
            Some(rust_capability(BootstrapEffect::ReadInput, || {
                crate::full_source_rust_binding_shell::prepare_full_source_rust_execution_context(
                    admission,
                    host_tools,
                    source_archives,
                )
            })?)
        }
        (None, None, None) => None,
        _ => {
            return Err(RustSourceProviderError::Validate(
                "full-source admission, host-tool manifest, and offline Rust source archives must be supplied together"
                    .to_string(),
            ));
        }
    };
    let recipe_bytes = rust_capability(BootstrapEffect::ReadInput, || {
        fs::read(recipe_path)
            .map_err(|err| RustSourceProviderError::Read(format!("recipe {}: {err}", recipe_path.display())))
    })?;
    if recipe_bytes.is_empty() {
        return Err(RustSourceProviderError::Read(format!("recipe {} is empty", recipe_path.display())));
    }
    let recipe_digest_blake3 = blake3::hash(&recipe_bytes).to_hex().to_string();
    debug_assert!(!recipe_bytes.is_empty());
    debug_assert_eq!(recipe_digest_blake3.len(), BLAKE3_DIGEST_HEX_LEN);
    let mut plan = rust_capability(BootstrapEffect::ReadInput, || {
        plan_materialization(recipe_path, route_plan_path, output_dir, scratch_dir, &recipe_digest_blake3)
    })?;
    plan.full_source_context = full_source_context;
    let route = rust_capability(BootstrapEffect::ReadInput, || load_rust_source_provider_route(&plan.route_plan_path))?;
    let boundary = prepare_first_stage_boundary(&plan, &route)?;
    let first_stage_script_digest =
        rust_capability(BootstrapEffect::WriteOutput, || write_first_stage_boundary(&boundary))?;
    let first_stage_sources = acquire_first_stage_sources(&boundary, verbose)?;
    rust_capability(BootstrapEffect::WriteOutput, || {
        write_first_stage_sources_manifest(&boundary, &first_stage_sources)
    })?;
    let first_stage_build = run_first_stage_build(&boundary, &first_stage_script_digest, verbose)?;
    rust_capability(BootstrapEffect::WriteOutput, || write_first_stage_build_manifest(&boundary, &first_stage_build))?;
    let first_stage_candidate = rust_capability(BootstrapEffect::WriteOutput, || {
        assemble_first_stage_provider_candidate(&boundary, &route, &first_stage_sources, &first_stage_build)
    })?;
    let first_stage_candidate_smoke = smoke_first_stage_provider_candidate(&boundary, &first_stage_candidate)?;
    rust_capability(BootstrapEffect::WriteOutput, || {
        write_first_stage_provider_candidate_manifest(&boundary, &first_stage_candidate)
    })?;
    let first_stage_bootstrap_candidate = bootstrap_candidate_from_first_stage(&first_stage_candidate);
    let rustc_stage1_runs =
        run_rustc_stage1_provider_candidate_chain(&plan, &route, &first_stage_bootstrap_candidate, verbose)?;
    let rustc_final_bootstrap_candidate = bootstrap_candidate_from_rustc_stage1(
        &rustc_stage1_runs
            .last()
            .ok_or_else(|| RustSourceProviderError::Validate("rustc stage1 chain produced no candidates".to_string()))?
            .candidate,
    );
    let rustc_final_run = run_rustc_final_provider_candidate(&plan, &route, &rustc_final_bootstrap_candidate, verbose)?;
    rust_capability(BootstrapEffect::WriteOutput, || {
        persist_stage_construction_evidence(&boundary, &first_stage_candidate, &rustc_stage1_runs, &rustc_final_run)
    })?;
    let binding_publication = admission_report_path
        .map(|report_path| {
            let host_tools = host_tool_manifest_path.ok_or_else(|| {
                RustSourceProviderError::Validate(
                    "full-source admission reached publication without its host-tool manifest".to_string(),
                )
            })?;
            rust_capability(BootstrapEffect::WriteOutput, || {
                crate::full_source_rust_binding_shell::bind_full_source_rust_provider_candidate(
                    &rustc_final_run.candidate.candidate_dir,
                    report_path,
                    host_tools,
                )
            })
        })
        .transpose()?;
    let materialized = rust_capability(BootstrapEffect::WriteOutput, || {
        promote_rustc_final_provider_candidate(&plan, &rustc_final_run)
    })?;
    if binding_publication.is_some() {
        rust_capability(BootstrapEffect::VerifyOutput, || {
            verify_optional_full_source_binding(&materialized.output_path, binding_publication.as_ref())
        })?;
    }
    rust_capability(BootstrapEffect::VerifyOutput, || {
        let observed = validate_materialized_rust_source_provider(&materialized.output_path)?;
        if observed.metadata_digest_blake3 != materialized.metadata_digest_blake3 {
            return Err(RustSourceProviderError::Validate("published provider metadata identity drifted".into()));
        }
        Ok(())
    })?;
    if let Err(err) = rust_capability(BootstrapEffect::WriteOutput, || {
        write_rustc_final_provider_candidate_manifest(&rustc_final_run.boundary, &rustc_final_run.candidate, true)
    }) {
        cleanup_failed_output(&materialized.output_path);
        return Err(err);
    }
    if verbose {
        emit_rust_source_materialization_progress(RustSourceMaterializationProgress {
            plan: &plan,
            boundary: &boundary,
            first_stage_candidate: &first_stage_candidate,
            first_stage_candidate_smoke: &first_stage_candidate_smoke,
            rustc_stage1_runs: &rustc_stage1_runs,
            rustc_final_run: &rustc_final_run,
        });
    }
    Ok(materialized)
}

struct RustStageConstructionEvidenceSource<'a> {
    stage_id: &'a str,
    plan_path: &'a Path,
    script_path: &'a Path,
    build_manifest_path: &'a Path,
    receipt_path: PathBuf,
    metadata_path: &'a Path,
    smoke_summary_path: PathBuf,
}

fn persist_stage_construction_evidence(
    first_boundary: &RustSourceProviderFirstStageBoundary,
    first_candidate: &RustSourceProviderFirstStageProviderCandidate,
    rustc_stage1_runs: &[RustSourceProviderRustcStage1ProviderCandidateRun],
    rustc_final_run: &RustSourceProviderRustcFinalProviderCandidateRun,
) -> Result<(), RustSourceProviderError> {
    let stage_count = rustc_stage1_runs.len().saturating_add(2);
    let stage_count_max = RUSTC_STAGE1_CHAIN_MAX_STAGES.saturating_add(2);
    if stage_count > stage_count_max {
        return Err(RustSourceProviderError::Validate(format!(
            "stage construction evidence count {stage_count} exceeds {stage_count_max}"
        )));
    }
    let evidence_root = rustc_final_run.candidate.candidate_dir.join(STAGE_CONSTRUCTION_EVIDENCE_RELATIVE_DIR);
    fs::create_dir(&evidence_root).map_err(|error| {
        RustSourceProviderError::Copy(format!(
            "create stage construction evidence {}: {error}",
            evidence_root.display()
        ))
    })?;
    persist_stage_construction_evidence_source(&evidence_root, RustStageConstructionEvidenceSource {
        stage_id: &first_boundary.stage_id,
        plan_path: &first_boundary.plan_path,
        script_path: &first_boundary.script_path,
        build_manifest_path: &first_boundary.build_manifest_path,
        receipt_path: first_candidate.candidate_dir.join(FIRST_STAGE_PROVIDER_RECEIPT_RELATIVE_PATH),
        metadata_path: &first_candidate.metadata_path,
        smoke_summary_path: first_boundary.provider_candidate_smoke_dir.join(SMOKE_EVIDENCE_SUMMARY_FILE),
    })?;
    for run in rustc_stage1_runs {
        persist_stage_construction_evidence_source(&evidence_root, RustStageConstructionEvidenceSource {
            stage_id: &run.boundary.stage_id,
            plan_path: &run.boundary.plan_path,
            script_path: &run.boundary.script_path,
            build_manifest_path: &run.boundary.build_manifest_path,
            receipt_path: run.candidate.candidate_dir.join(RUSTC_STAGE1_PROVIDER_RECEIPT_RELATIVE_PATH),
            metadata_path: &run.candidate.metadata_path,
            smoke_summary_path: run.boundary.provider_candidate_smoke_dir.join(SMOKE_EVIDENCE_SUMMARY_FILE),
        })?;
    }
    persist_stage_construction_evidence_source(&evidence_root, RustStageConstructionEvidenceSource {
        stage_id: &rustc_final_run.boundary.stage_id,
        plan_path: &rustc_final_run.boundary.plan_path,
        script_path: &rustc_final_run.boundary.script_path,
        build_manifest_path: &rustc_final_run.boundary.build_manifest_path,
        receipt_path: rustc_final_run.candidate.candidate_dir.join(RUSTC_FINAL_PROVIDER_RECEIPT_RELATIVE_PATH),
        metadata_path: &rustc_final_run.candidate.metadata_path,
        smoke_summary_path: rustc_final_run.boundary.provider_candidate_smoke_dir.join(SMOKE_EVIDENCE_SUMMARY_FILE),
    })
}

fn persist_stage_construction_evidence_source(
    evidence_root: &Path,
    source: RustStageConstructionEvidenceSource<'_>,
) -> Result<(), RustSourceProviderError> {
    let stage_dir = evidence_root.join(safe_source_component(source.stage_id)?);
    fs::create_dir(&stage_dir).map_err(|error| {
        RustSourceProviderError::Copy(format!("create stage evidence {}: {error}", stage_dir.display()))
    })?;
    let files = [
        (source.plan_path, STAGE_EVIDENCE_PLAN_FILE),
        (source.script_path, STAGE_EVIDENCE_SCRIPT_FILE),
        (source.build_manifest_path, STAGE_EVIDENCE_BUILD_FILE),
        (source.receipt_path.as_path(), STAGE_EVIDENCE_RECEIPT_FILE),
        (source.metadata_path, STAGE_EVIDENCE_METADATA_FILE),
        (source.smoke_summary_path.as_path(), STAGE_EVIDENCE_SMOKE_FILE),
    ];
    assert_eq!(files.len(), STAGE_CONSTRUCTION_EVIDENCE_FILE_COUNT);
    assert!(!source.stage_id.is_empty());
    for (source_path, file_name) in files {
        copy_stage_construction_evidence_file(source_path, &stage_dir.join(file_name))?;
    }
    Ok(())
}

fn copy_stage_construction_evidence_file(
    source_path: &Path,
    destination: &Path,
) -> Result<(), RustSourceProviderError> {
    if !source_path.is_file() {
        return Err(RustSourceProviderError::Copy(format!(
            "stage construction evidence source {} is missing",
            source_path.display()
        )));
    }
    let source_digest_blake3 = file_digest_blake3(source_path)?;
    fs::copy(source_path, destination).map_err(|error| {
        RustSourceProviderError::Copy(format!(
            "copy stage construction evidence {} -> {}: {error}",
            source_path.display(),
            destination.display()
        ))
    })?;
    let destination_digest_blake3 = file_digest_blake3(destination)?;
    if destination_digest_blake3 != source_digest_blake3 {
        let _ = fs::remove_file(destination);
        return Err(RustSourceProviderError::Digest(format!(
            "stage construction evidence {} expected {}, got {}",
            destination.display(),
            source_digest_blake3,
            destination_digest_blake3
        )));
    }
    debug_assert!(destination.is_file());
    debug_assert_eq!(destination_digest_blake3, source_digest_blake3);
    Ok(())
}

fn verify_materialized_full_source_binding(
    output_dir: &Path,
    publication: &crate::full_source_rust_binding_shell::FullSourceRustBindingPublication,
) -> Result<(), RustSourceProviderError> {
    let copied_path = output_dir.join(crate::full_source_rust_binding_shell::FULL_SOURCE_RUST_BINDING_RELATIVE_PATH);
    let bytes = fs::read(&copied_path).map_err(|error| {
        RustSourceProviderError::Read(format!("copied full-source binding {}: {error}", copied_path.display()))
    })?;
    if bytes.is_empty() {
        return Err(RustSourceProviderError::Read(format!(
            "copied full-source binding {} is empty",
            copied_path.display()
        )));
    }
    let copied_digest = blake3::hash(&bytes).to_hex().to_string();
    if copied_digest != publication.content_digest_blake3 {
        return Err(RustSourceProviderError::Digest(format!(
            "copied full-source binding digest expected {}, got {}",
            publication.content_digest_blake3, copied_digest
        )));
    }
    debug_assert_ne!(publication.path, copied_path);
    debug_assert!(publication.native_artifact_count > 1);
    Ok(())
}

fn promote_rustc_final_provider_candidate(
    materialization: &RustSourceProviderMaterializationPlan,
    run: &RustSourceProviderRustcFinalProviderCandidateRun,
) -> Result<RustSourceProviderMaterialization, RustSourceProviderError> {
    if run.candidate.stage_id != run.boundary.stage_id {
        return Err(RustSourceProviderError::Validate(format!(
            "rustc final candidate stage expected {}, got {}",
            run.boundary.stage_id, run.candidate.stage_id
        )));
    }
    if run.candidate.candidate_dir != run.boundary.provider_candidate_dir {
        return Err(RustSourceProviderError::Validate(format!(
            "rustc final candidate dir expected {}, got {}",
            run.boundary.provider_candidate_dir.display(),
            run.candidate.candidate_dir.display()
        )));
    }
    if materialization.output_dir != run.boundary.output_dir {
        return Err(RustSourceProviderError::Validate(format!(
            "rust source provider output expected {}, got {}",
            materialization.output_dir.display(),
            run.boundary.output_dir.display()
        )));
    }
    debug_assert_eq!(run.candidate.stage_id, run.boundary.stage_id);
    debug_assert_eq!(materialization.output_dir, run.boundary.output_dir);
    let candidate_validation = validate_materialized_rust_source_provider(&run.candidate.candidate_dir)?;
    let candidate_stage_evidence_path = run.candidate.candidate_dir.join(STAGE_CONSTRUCTION_EVIDENCE_RELATIVE_DIR);
    validate_first_stage_build_product(&candidate_stage_evidence_path, STAGE_CONSTRUCTION_EVIDENCE_RELATIVE_DIR)?;
    let candidate_stage_evidence_digest_blake3 = content_digest_blake3(&candidate_stage_evidence_path)?;
    if candidate_validation.metadata_digest_blake3 != run.candidate.metadata_digest_blake3 {
        return Err(RustSourceProviderError::Validate(format!(
            "rustc final candidate metadata digest expected {}, got {}",
            run.candidate.metadata_digest_blake3, candidate_validation.metadata_digest_blake3
        )));
    }
    copy_provider_tree(&run.candidate.candidate_dir, &materialization.output_dir)?;
    let output_validation = match validate_materialized_rust_source_provider(&materialization.output_dir) {
        Ok(validation) => validation,
        Err(err) => {
            cleanup_failed_output(&materialization.output_dir);
            return Err(err);
        }
    };
    if output_validation.metadata_digest_blake3 != run.candidate.metadata_digest_blake3 {
        cleanup_failed_output(&materialization.output_dir);
        return Err(RustSourceProviderError::Validate(format!(
            "materialized provider metadata digest expected {}, got {}",
            run.candidate.metadata_digest_blake3, output_validation.metadata_digest_blake3
        )));
    }
    let output_stage_evidence_path = materialization.output_dir.join(STAGE_CONSTRUCTION_EVIDENCE_RELATIVE_DIR);
    let output_stage_evidence_digest_blake3 = match content_digest_blake3(&output_stage_evidence_path) {
        Ok(digest) => digest,
        Err(error) => {
            cleanup_failed_output(&materialization.output_dir);
            return Err(error);
        }
    };
    if output_stage_evidence_digest_blake3 != candidate_stage_evidence_digest_blake3 {
        cleanup_failed_output(&materialization.output_dir);
        return Err(RustSourceProviderError::Digest(format!(
            "materialized stage construction evidence expected {}, got {}",
            candidate_stage_evidence_digest_blake3, output_stage_evidence_digest_blake3
        )));
    }
    Ok(RustSourceProviderMaterialization {
        output_path: materialization.output_dir.clone(),
        recipe_digest_blake3: materialization.recipe_digest_blake3.clone(),
        metadata_path: output_validation.metadata_path,
        metadata_digest_blake3: output_validation.metadata_digest_blake3,
    })
}

struct RustSourceMaterializationProgress<'a> {
    plan: &'a RustSourceProviderMaterializationPlan,
    boundary: &'a RustSourceProviderFirstStageBoundary,
    first_stage_candidate: &'a RustSourceProviderFirstStageProviderCandidate,
    first_stage_candidate_smoke: &'a RustSourceProviderSmokeEvidence,
    rustc_stage1_runs: &'a [RustSourceProviderRustcStage1ProviderCandidateRun],
    rustc_final_run: &'a RustSourceProviderRustcFinalProviderCandidateRun,
}

fn emit_rust_source_materialization_progress(progress: RustSourceMaterializationProgress<'_>) {
    eprintln!("Rust source provider recipe: {}", progress.plan.recipe_path.display());
    eprintln!("  recipe_digest_blake3: {}", progress.plan.recipe_digest_blake3);
    eprintln!("  route_plan: {}", progress.boundary.route_plan_path.display());
    eprintln!("  route_plan_digest_blake3: {}", progress.boundary.route_plan_digest_blake3);
    eprintln!("  route_policy_digest_blake3: {}", progress.boundary.route_policy_digest_blake3);
    eprintln!("  planned_output: {}", progress.plan.output_dir.display());
    eprintln!("  planned_scratch: {}", progress.plan.scratch_dir.display());
    emit_first_stage_progress(progress.boundary, progress.first_stage_candidate, progress.first_stage_candidate_smoke);
    for run in progress.rustc_stage1_runs {
        emit_rustc_stage1_progress(run);
    }
    emit_rustc_final_progress(progress.rustc_final_run);
}

fn emit_first_stage_progress(
    boundary: &RustSourceProviderFirstStageBoundary,
    candidate: &RustSourceProviderFirstStageProviderCandidate,
    smoke: &RustSourceProviderSmokeEvidence,
) {
    eprintln!("  first_stage_id: {}", boundary.stage_id);
    eprintln!("  first_stage_script: {}", boundary.script_path.display());
    eprintln!("  first_stage_plan: {}", boundary.plan_path.display());
    eprintln!("  first_stage_sources: {}", boundary.sources_manifest_path.display());
    eprintln!("  first_stage_build: {}", boundary.build_manifest_path.display());
    eprintln!("  first_stage_build_log: {}", boundary.build_log_path.display());
    eprintln!("  first_stage_provider_candidate: {}", candidate.candidate_dir.display());
    eprintln!("  first_stage_provider_candidate_manifest: {}", boundary.provider_candidate_manifest_path.display());
    eprintln!("  first_stage_provider_candidate_smoke: {}", smoke.summary_path.display());
}

fn emit_rustc_stage1_progress(run: &RustSourceProviderRustcStage1ProviderCandidateRun) {
    eprintln!("  rustc_stage1_id: {}", run.boundary.stage_id);
    eprintln!("  rustc_stage1_plan: {}", run.boundary.plan_path.display());
    eprintln!("  rustc_stage1_sources: {}", run.boundary.sources_manifest_path.display());
    eprintln!("  rustc_stage1_build: {}", run.boundary.build_manifest_path.display());
    eprintln!("  rustc_stage1_build_log: {}", run.boundary.build_log_path.display());
    eprintln!("  rustc_stage1_provider_candidate: {}", run.candidate.candidate_dir.display());
    eprintln!(
        "  rustc_stage1_provider_candidate_manifest: {}",
        run.boundary.provider_candidate_manifest_path.display()
    );
    eprintln!("  rustc_stage1_provider_candidate_smoke: {}", run.smoke.summary_path.display());
}

fn emit_rustc_final_progress(run: &RustSourceProviderRustcFinalProviderCandidateRun) {
    eprintln!("  rustc_final_id: {}", run.boundary.stage_id);
    eprintln!("  rustc_final_plan: {}", run.boundary.plan_path.display());
    eprintln!("  rustc_final_sources: {}", run.boundary.sources_manifest_path.display());
    eprintln!("  rustc_final_build: {}", run.boundary.build_manifest_path.display());
    eprintln!("  rustc_final_build_log: {}", run.boundary.build_log_path.display());
    eprintln!("  rustc_final_provider_candidate: {}", run.candidate.candidate_dir.display());
    eprintln!(
        "  rustc_final_provider_candidate_manifest: {}",
        run.boundary.provider_candidate_manifest_path.display()
    );
    eprintln!("  rustc_final_provider_candidate_smoke: {}", run.smoke.summary_path.display());
}

pub(crate) fn import_rust_source_provider(
    import_dir: &Path,
    output_dir: &Path,
) -> Result<RustSourceProviderImport, RustSourceProviderError> {
    rust_capability(BootstrapEffect::ReadInput, || validate_import_request(import_dir, output_dir))?;
    let source_validation =
        rust_capability(BootstrapEffect::ReadInput, || validate_materialized_rust_source_provider(import_dir))?;
    rust_capability(BootstrapEffect::WriteOutput, || copy_provider_tree(import_dir, output_dir))?;
    let validation = match rust_capability(BootstrapEffect::VerifyOutput, || {
        let actual = validate_materialized_rust_source_provider(output_dir)?;
        if actual.metadata_digest_blake3 != source_validation.metadata_digest_blake3 {
            return Err(RustSourceProviderError::Validate(
                "imported provider metadata differs from validated input".into(),
            ));
        }
        Ok(actual)
    }) {
        Ok(validation) => validation,
        Err(err) => {
            cleanup_failed_output(output_dir);
            return Err(err);
        }
    };
    Ok(RustSourceProviderImport {
        input_path: import_dir.to_path_buf(),
        output_path: output_dir.to_path_buf(),
        validation,
    })
}

pub(crate) fn smoke_rust_source_provider(
    provider_dir: &Path,
    scratch_dir: &Path,
) -> Result<RustSourceProviderSmoke, RustSourceProviderError> {
    let validation =
        rust_capability(BootstrapEffect::ReadInput, || validate_materialized_rust_source_provider(provider_dir))?;
    let plan = plan_smoke(provider_dir, scratch_dir, &validation.metadata)?;
    rust_capability(BootstrapEffect::WriteOutput, || {
        fs::create_dir_all(&plan.scratch_dir).map_err(|err| {
            RustSourceProviderError::Smoke(format!("create smoke scratch {}: {err}", plan.scratch_dir.display()))
        })
    })?;
    let source = smoke_source_text();
    debug_assert!(!source.is_empty());
    debug_assert_eq!(plan.provider_dir, provider_dir);
    rust_capability(BootstrapEffect::WriteOutput, || {
        fs::write(&plan.source_path, source).map_err(|err| {
            RustSourceProviderError::Smoke(format!("write smoke source {}: {err}", plan.source_path.display()))
        })
    })?;
    let rustc_args = smoke_rustc_args(&plan);
    let output = rust_capability(BootstrapEffect::SmokeProvider, || {
        let output = run_smoke_rustc_with_bounded_launch_retry(&plan.rustc_path, &rustc_args)
            .map_err(|err| RustSourceProviderError::Smoke(format!("launch {}: {err}", plan.rustc_path.display())))?;
        let stdout = bounded_output_text(&output.stdout);
        let stderr = bounded_output_text(&output.stderr);
        if !output.status.success() {
            return Err(RustSourceProviderError::Smoke(format!(
                "rustc smoke failed with status {}; stdout={stdout:?}; stderr={stderr:?}",
                output.status
            )));
        }
        Ok(output)
    })?;
    let stdout = bounded_output_text(&output.stdout);
    let stderr = bounded_output_text(&output.stderr);
    let output_digest_blake3 = rust_capability(BootstrapEffect::VerifyOutput, || {
        if !plan.output_path.is_file() {
            return Err(RustSourceProviderError::Smoke(format!(
                "smoke output {} was not created",
                plan.output_path.display()
            )));
        }
        file_digest_blake3(&plan.output_path)
    })?;
    Ok(RustSourceProviderSmoke {
        provider_path: plan.provider_dir,
        scratch_dir: plan.scratch_dir,
        rustc_path: plan.rustc_path,
        source_path: plan.source_path,
        output_path: plan.output_path,
        output_digest_blake3,
        target_triple: plan.target_triple,
        stdout,
        stderr,
    })
}

pub(crate) fn persist_rust_source_provider_smoke_evidence(
    evidence_dir: &Path,
    smoke: &RustSourceProviderSmoke,
    validation: &RustSourceProviderDirectoryValidation,
) -> Result<RustSourceProviderSmokeEvidence, RustSourceProviderError> {
    if evidence_dir.as_os_str().is_empty() {
        return Err(RustSourceProviderError::Smoke("smoke evidence dir is empty".to_string()));
    }
    rust_capability(BootstrapEffect::WriteOutput, || {
        fs::create_dir_all(evidence_dir).map_err(|err| {
            RustSourceProviderError::Smoke(format!("create smoke evidence dir {}: {err}", evidence_dir.display()))
        })
    })?;
    let evidence = smoke_evidence_paths(evidence_dir, smoke, validation);
    rust_capability(BootstrapEffect::WriteOutput, || copy_evidence_file(&smoke.source_path, &evidence.source_path))?;
    rust_capability(BootstrapEffect::WriteOutput, || copy_evidence_file(&smoke.output_path, &evidence.output_path))?;
    rust_capability(BootstrapEffect::WriteOutput, || {
        copy_evidence_file(&validation.metadata_path, &evidence.metadata_path)
    })?;
    rust_capability(BootstrapEffect::WriteOutput, || write_evidence_text(&evidence.stdout_path, &smoke.stdout))?;
    rust_capability(BootstrapEffect::WriteOutput, || write_evidence_text(&evidence.stderr_path, &smoke.stderr))?;
    let copied_output_digest =
        rust_capability(BootstrapEffect::VerifyOutput, || file_digest_blake3(&evidence.output_path))?;
    if copied_output_digest != smoke.output_digest_blake3 {
        return Err(RustSourceProviderError::Smoke("copied smoke output digest mismatch".to_string()));
    }
    let copied_metadata_digest =
        rust_capability(BootstrapEffect::VerifyOutput, || file_digest_blake3(&evidence.metadata_path))?;
    debug_assert_eq!(copied_output_digest.len(), BLAKE3_DIGEST_HEX_LEN);
    debug_assert_eq!(copied_metadata_digest.len(), BLAKE3_DIGEST_HEX_LEN);
    if copied_metadata_digest != validation.metadata_digest_blake3 {
        return Err(RustSourceProviderError::Smoke("copied provider metadata digest mismatch".to_string()));
    }
    rust_capability(BootstrapEffect::WriteOutput, || write_smoke_evidence_summary(&evidence, smoke, validation))?;
    rust_capability(BootstrapEffect::VerifyOutput, || {
        crate::bootstrap_effect_port::verify_content(&evidence.stdout_path, smoke.stdout.as_bytes())
            .map_err(|error| RustSourceProviderError::Smoke(error.to_string()))?;
        crate::bootstrap_effect_port::verify_content(&evidence.stderr_path, smoke.stderr.as_bytes())
            .map_err(|error| RustSourceProviderError::Smoke(error.to_string()))
    })?;
    Ok(evidence)
}

pub(crate) fn validate_materialized_rust_source_provider(
    provider_dir: &Path,
) -> Result<RustSourceProviderDirectoryValidation, RustSourceProviderError> {
    rust_capability(BootstrapEffect::ReadInput, || {
        let metadata_path = provider_dir.join(RUST_SOURCE_PROVIDER_METADATA_PATH);
        let metadata_bytes = fs::read(&metadata_path).map_err(|err| {
            RustSourceProviderError::Read(format!("provider metadata {}: {err}", metadata_path.display()))
        })?;
        if metadata_bytes.is_empty() {
            return Err(RustSourceProviderError::Read(format!(
                "provider metadata {} is empty",
                metadata_path.display()
            )));
        }
        let metadata_digest_blake3 = blake3::hash(&metadata_bytes).to_hex().to_string();
        debug_assert!(!metadata_bytes.is_empty());
        debug_assert_eq!(metadata_digest_blake3.len(), BLAKE3_DIGEST_HEX_LEN);
        let metadata = serde_json::from_slice::<RustSourceProviderMetadata>(&metadata_bytes).map_err(|err| {
            RustSourceProviderError::Parse(format!("provider metadata {}: {err}", metadata_path.display()))
        })?;
        let observed = observed_provider_artifacts(provider_dir, &metadata)?;
        let observed_receipts = observed_provider_receipts(provider_dir, &metadata)?;
        crate::source_toolchain_closure::enforce_observed_rust_source_provider_artifacts(&metadata, &observed)
            .map_err(|err| RustSourceProviderError::Validate(err.message().to_string()))?;
        let validation = crate::source_toolchain_closure::enforce_observed_rust_source_provider_receipts(
            &metadata,
            &observed_receipts,
        )
        .map_err(|err| RustSourceProviderError::Validate(err.message().to_string()))?;
        Ok(RustSourceProviderDirectoryValidation {
            metadata_path,
            metadata_digest_blake3,
            metadata,
            validation,
        })
    })
}

fn smoke_evidence_paths(
    evidence_dir: &Path,
    smoke: &RustSourceProviderSmoke,
    validation: &RustSourceProviderDirectoryValidation,
) -> RustSourceProviderSmokeEvidence {
    RustSourceProviderSmokeEvidence {
        evidence_dir: evidence_dir.to_path_buf(),
        summary_path: evidence_dir.join(SMOKE_EVIDENCE_SUMMARY_FILE),
        stdout_path: evidence_dir.join(SMOKE_EVIDENCE_STDOUT_FILE),
        stderr_path: evidence_dir.join(SMOKE_EVIDENCE_STDERR_FILE),
        source_path: evidence_dir.join(SMOKE_EVIDENCE_SOURCE_FILE),
        output_path: evidence_dir.join(SMOKE_EVIDENCE_OUTPUT_FILE),
        metadata_path: evidence_dir.join(SMOKE_EVIDENCE_METADATA_FILE),
        output_digest_blake3: smoke.output_digest_blake3.clone(),
        metadata_digest_blake3: validation.metadata_digest_blake3.clone(),
        policy_digest_blake3: validation.validation.policy_digest_blake3.clone(),
    }
}

fn write_smoke_evidence_summary(
    evidence: &RustSourceProviderSmokeEvidence,
    smoke: &RustSourceProviderSmoke,
    validation: &RustSourceProviderDirectoryValidation,
) -> Result<(), RustSourceProviderError> {
    let summary = serde_json::json!({
        "schema": SMOKE_EVIDENCE_SCHEMA,
        "provider_path": smoke.provider_path,
        "rustc_path": smoke.rustc_path,
        "target_triple": smoke.target_triple,
        "stdout_path": evidence.stdout_path,
        "stderr_path": evidence.stderr_path,
        "source_path": evidence.source_path,
        "output_path": evidence.output_path,
        "output_digest_blake3": evidence.output_digest_blake3,
        "metadata": {
            "original_path": validation.metadata_path,
            "evidence_path": evidence.metadata_path,
            "metadata_digest_blake3": evidence.metadata_digest_blake3,
            "policy_digest_blake3": evidence.policy_digest_blake3,
            "host_triple": validation.metadata.host_triple,
            "target_triple": validation.metadata.target_triple,
            "artifact_count": validation.validation.artifact_count,
            "source_count": validation.validation.source_count,
            "receipt_count": validation.validation.receipt_count,
        }
    });
    let bytes = serde_json::to_vec_pretty(&summary)
        .map_err(|err| RustSourceProviderError::Smoke(format!("serialize smoke evidence summary: {err}")))?;
    debug_assert!(!bytes.is_empty());
    debug_assert!(!evidence.output_digest_blake3.is_empty());
    fs::write(&evidence.summary_path, &bytes).map_err(|err| {
        RustSourceProviderError::Smoke(format!(
            "write smoke evidence summary {}: {err}",
            evidence.summary_path.display()
        ))
    })?;
    rust_capability(BootstrapEffect::VerifyOutput, || {
        crate::bootstrap_effect_port::verify_content(&evidence.summary_path, &bytes)
            .map_err(|error| RustSourceProviderError::Smoke(error.to_string()))
    })
}

fn copy_evidence_file(source_path: &Path, dest_path: &Path) -> Result<(), RustSourceProviderError> {
    fs::copy(source_path, dest_path).map_err(|err| {
        RustSourceProviderError::Smoke(format!(
            "copy evidence {} -> {}: {err}",
            source_path.display(),
            dest_path.display()
        ))
    })?;
    Ok(())
}

fn write_evidence_text(path: &Path, text: &str) -> Result<(), RustSourceProviderError> {
    fs::write(path, text).map_err(|err| RustSourceProviderError::Smoke(format!("write {}: {err}", path.display())))
}

fn write_json_pretty<T: serde::Serialize>(path: &Path, value: &T, label: &str) -> Result<(), RustSourceProviderError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| RustSourceProviderError::Parse(format!("serialize {label}: {err}")))?;
    let parent = path
        .parent()
        .ok_or_else(|| RustSourceProviderError::Read(format!("{} has no parent", path.display())))?;
    rust_capability(BootstrapEffect::WriteOutput, || {
        fs::create_dir_all(parent)
            .map_err(|err| RustSourceProviderError::Read(format!("create {}: {err}", parent.display())))?;
        fs::write(path, &bytes)
            .map_err(|err| RustSourceProviderError::Read(format!("write {label} {}: {err}", path.display())))
    })?;
    crate::bootstrap_effect_port::verify_content(path, &bytes)
        .map_err(|error| RustSourceProviderError::Validate(error.to_string()))
}

fn validate_import_request(import_dir: &Path, output_dir: &Path) -> Result<(), RustSourceProviderError> {
    if import_dir.as_os_str().is_empty() {
        return Err(RustSourceProviderError::Read("import dir is empty".to_string()));
    }
    if output_dir.as_os_str().is_empty() {
        return Err(RustSourceProviderError::Read("output dir is empty".to_string()));
    }
    if !import_dir.is_dir() {
        return Err(RustSourceProviderError::Read(format!("import dir {} is not a directory", import_dir.display())));
    }
    if output_dir.exists() {
        return Err(RustSourceProviderError::Copy(format!("output dir {} already exists", output_dir.display())));
    }
    Ok(())
}

fn plan_materialization(
    recipe_path: &Path,
    route_plan_path: Option<&Path>,
    output_dir: &Path,
    scratch_dir: &Path,
    recipe_digest_blake3: &str,
) -> Result<RustSourceProviderMaterializationPlan, RustSourceProviderError> {
    if recipe_path.as_os_str().is_empty() {
        return Err(RustSourceProviderError::Read("recipe path is empty".to_string()));
    }
    if output_dir.as_os_str().is_empty() {
        return Err(RustSourceProviderError::Read("output dir is empty".to_string()));
    }
    if output_dir.exists() {
        return Err(RustSourceProviderError::Copy(format!("output dir {} already exists", output_dir.display())));
    }
    if scratch_dir.as_os_str().is_empty() {
        return Err(RustSourceProviderError::Read("scratch dir is empty".to_string()));
    }
    if recipe_digest_blake3.is_empty() {
        return Err(RustSourceProviderError::Digest("recipe digest is empty".to_string()));
    }
    let route_plan_path = match route_plan_path {
        Some(path) => validate_explicit_route_plan_path(path)?,
        None => route_plan_path_for_recipe(recipe_path)?,
    };
    debug_assert!(!recipe_path.as_os_str().is_empty());
    debug_assert!(!route_plan_path.as_os_str().is_empty());
    Ok(RustSourceProviderMaterializationPlan {
        recipe_path: recipe_path.to_path_buf(),
        output_dir: output_dir.to_path_buf(),
        scratch_dir: scratch_dir.to_path_buf(),
        recipe_digest_blake3: recipe_digest_blake3.to_string(),
        route_plan_path,
        full_source_context: None,
    })
}

fn validate_explicit_route_plan_path(path: &Path) -> Result<PathBuf, RustSourceProviderError> {
    if path.as_os_str().is_empty() {
        return Err(RustSourceProviderError::Read("route plan path is empty".to_string()));
    }
    Ok(path.to_path_buf())
}

fn route_plan_path_for_recipe(recipe_path: &Path) -> Result<PathBuf, RustSourceProviderError> {
    let parent = recipe_path
        .parent()
        .ok_or_else(|| RustSourceProviderError::Read(format!("recipe {} has no parent", recipe_path.display())))?;
    Ok(parent.join(RUST_SOURCE_PROVIDER_PLAN_FILE))
}

fn load_rust_source_provider_route(plan_path: &Path) -> Result<LoadedRustSourceProviderRoute, RustSourceProviderError> {
    debug_assert!(!plan_path.as_os_str().is_empty());
    let plan_bytes = fs::read(plan_path)
        .map_err(|err| RustSourceProviderError::Read(format!("route plan {}: {err}", plan_path.display())))?;
    if plan_bytes.is_empty() {
        return Err(RustSourceProviderError::Read(format!("route plan {} is empty", plan_path.display())));
    }
    let plan_digest_blake3 = blake3::hash(&plan_bytes).to_hex().to_string();
    debug_assert_eq!(plan_digest_blake3.len(), BLAKE3_DIGEST_HEX_LEN);
    let nickel_search_dirs: Vec<OsString> = Vec::new();
    let plan: RustSourceProviderBootstrapPlan =
        crunch_eval::evaluate_and_deserialize(plan_path, &nickel_search_dirs)
            .map_err(|err| RustSourceProviderError::Parse(format!("route plan {}: {err}", plan_path.display())))?;
    let validation = crate::source_toolchain_closure::validate_rust_source_provider_bootstrap_plan(&plan)
        .map_err(|err| RustSourceProviderError::Validate(err.message().to_string()))?;
    Ok(LoadedRustSourceProviderRoute {
        plan_path: plan_path.to_path_buf(),
        plan_digest_blake3,
        plan,
        validation,
    })
}

fn prepare_first_stage_boundary(
    materialization: &RustSourceProviderMaterializationPlan,
    route: &LoadedRustSourceProviderRoute,
) -> Result<RustSourceProviderFirstStageBoundary, RustSourceProviderError> {
    let stage = select_first_mrustc_stage(&route.plan)?;
    validate_first_stage_outputs(stage)?;
    let sources = sources_for_stage(&route.plan, stage)?;
    let expected_outputs = expected_outputs_for_stage(&route.plan, stage)?;
    debug_assert!(!stage.id.is_empty());
    debug_assert!(!expected_outputs.is_empty());
    Ok(RustSourceProviderFirstStageBoundary {
        route_plan_path: route.plan_path.clone(),
        route_plan_digest_blake3: route.plan_digest_blake3.clone(),
        route_policy_digest_blake3: route.validation.policy_digest_blake3.clone(),
        stage_id: stage.id.clone(),
        stage_kind: stage.kind,
        rust_version: stage.rust_version.clone(),
        host_triple: route.plan.host_triple.clone(),
        target_triple: route.plan.target_triple.clone(),
        mrustc_target_version: mrustc_target_version(&stage.rust_version),
        source_ids: stage.source_ids.clone(),
        sources,
        expected_outputs,
        archive_dir: materialization.scratch_dir.join(FIRST_STAGE_ARCHIVE_DIR),
        source_dir: materialization.scratch_dir.join(FIRST_STAGE_SOURCE_DIR),
        build_dir: materialization.scratch_dir.join(FIRST_STAGE_BUILD_DIR),
        output_dir: materialization.output_dir.clone(),
        plan_path: materialization.scratch_dir.join(FIRST_STAGE_PLAN_FILE),
        sources_manifest_path: materialization.scratch_dir.join(FIRST_STAGE_SOURCES_MANIFEST_FILE),
        build_manifest_path: materialization.scratch_dir.join(FIRST_STAGE_BUILD_MANIFEST_FILE),
        build_log_path: materialization.scratch_dir.join(FIRST_STAGE_BUILD_LOG_FILE),
        provider_candidate_dir: materialization.scratch_dir.join(FIRST_STAGE_PROVIDER_CANDIDATE_DIR),
        provider_candidate_manifest_path: materialization
            .scratch_dir
            .join(FIRST_STAGE_PROVIDER_CANDIDATE_MANIFEST_FILE),
        provider_candidate_smoke_dir: materialization.scratch_dir.join(FIRST_STAGE_PROVIDER_CANDIDATE_SMOKE_DIR),
        provider_candidate_smoke_work_dir: materialization
            .scratch_dir
            .join(FIRST_STAGE_PROVIDER_CANDIDATE_SMOKE_DIR)
            .join(FIRST_STAGE_PROVIDER_CANDIDATE_SMOKE_WORK_DIR),
        script_path: materialization.scratch_dir.join(FIRST_STAGE_SCRIPT_FILE),
        full_source_context: materialization.full_source_context.clone(),
    })
}

fn select_first_mrustc_stage(
    plan: &RustSourceProviderBootstrapPlan,
) -> Result<&RustSourceProviderBootstrapStage, RustSourceProviderError> {
    let mut matches = plan.stages.iter().filter(|stage| stage.kind == RustSourceProviderBootstrapStageKind::MrustcSeed);
    let Some(stage) = matches.next() else {
        return Err(RustSourceProviderError::Validate("rust source route has no mrustc seed stage".to_string()));
    };
    if matches.next().is_none() {
        return Ok(stage);
    }
    Err(RustSourceProviderError::Validate("rust source route has multiple mrustc seed stages".to_string()))
}

fn validate_first_stage_outputs(stage: &RustSourceProviderBootstrapStage) -> Result<(), RustSourceProviderError> {
    for role in REQUIRED_FIRST_STAGE_OUTPUT_ROLES {
        if stage.outputs.contains(&role) {
            continue;
        }
        return Err(RustSourceProviderError::Validate(format!(
            "first mrustc stage '{}' lacks output role {role:?}",
            stage.id
        )));
    }
    Ok(())
}

fn mrustc_target_version(rust_version: &str) -> String {
    rust_version.strip_suffix(".0").unwrap_or(rust_version).to_string()
}

fn prepare_rustc_stage1_boundary(
    materialization: &RustSourceProviderMaterializationPlan,
    route: &LoadedRustSourceProviderRoute,
    bootstrap_candidate: &RustSourceProviderBootstrapProviderCandidate,
    scratch_layout: RustcStage1ScratchLayout,
) -> Result<RustSourceProviderRustcStage1Boundary, RustSourceProviderError> {
    let stage = select_next_rustc_stage1_stage(&route.plan, bootstrap_candidate)?;
    validate_rustc_stage1_outputs(stage)?;
    let sources = sources_for_stage(&route.plan, stage)?;
    let expected_outputs = expected_outputs_for_stage(&route.plan, stage)?;
    let stage_root = rustc_stage1_stage_root(materialization, &stage.id, scratch_layout)?;
    debug_assert!(!stage.id.is_empty());
    debug_assert!(!stage_root.as_os_str().is_empty());
    Ok(RustSourceProviderRustcStage1Boundary {
        route_plan_path: route.plan_path.clone(),
        route_plan_digest_blake3: route.plan_digest_blake3.clone(),
        route_policy_digest_blake3: route.validation.policy_digest_blake3.clone(),
        stage_id: stage.id.clone(),
        stage_kind: stage.kind,
        bootstrap_stage_id: stage.bootstrap_stage_id.clone(),
        rust_version: stage.rust_version.clone(),
        host_triple: route.plan.host_triple.clone(),
        target_triple: route.plan.target_triple.clone(),
        source_ids: stage.source_ids.clone(),
        sources,
        expected_outputs,
        bootstrap_provider_candidate_dir: bootstrap_candidate.candidate_dir.clone(),
        bootstrap_provider_metadata_digest_blake3: bootstrap_candidate.metadata_digest_blake3.clone(),
        bootstrap_provider_policy_digest_blake3: bootstrap_candidate.policy_digest_blake3.clone(),
        archive_dir: stage_root.join(RUSTC_STAGE1_ARCHIVE_DIR),
        source_dir: stage_root.join(RUSTC_STAGE1_SOURCE_DIR),
        build_dir: stage_root.join(RUSTC_STAGE1_BUILD_DIR),
        stage_output_dir: stage_root.join(RUSTC_STAGE1_OUTPUT_DIR),
        output_dir: materialization.output_dir.clone(),
        plan_path: stage_root.join(RUSTC_STAGE1_PLAN_FILE),
        sources_manifest_path: stage_root.join(RUSTC_STAGE1_SOURCES_MANIFEST_FILE),
        build_manifest_path: stage_root.join(RUSTC_STAGE1_BUILD_MANIFEST_FILE),
        build_log_path: stage_root.join(RUSTC_STAGE1_BUILD_LOG_FILE),
        script_path: stage_root.join(RUSTC_STAGE1_SCRIPT_FILE),
        provider_candidate_dir: stage_root.join(RUSTC_STAGE1_PROVIDER_CANDIDATE_DIR),
        provider_candidate_manifest_path: stage_root.join(RUSTC_STAGE1_PROVIDER_CANDIDATE_MANIFEST_FILE),
        provider_candidate_smoke_dir: stage_root.join(RUSTC_STAGE1_PROVIDER_CANDIDATE_SMOKE_DIR),
        provider_candidate_smoke_work_dir: stage_root
            .join(RUSTC_STAGE1_PROVIDER_CANDIDATE_SMOKE_DIR)
            .join(RUSTC_STAGE1_PROVIDER_CANDIDATE_SMOKE_WORK_DIR),
        full_source_context: materialization.full_source_context.clone(),
    })
}

fn bootstrap_candidate_from_first_stage(
    candidate: &RustSourceProviderFirstStageProviderCandidate,
) -> RustSourceProviderBootstrapProviderCandidate {
    RustSourceProviderBootstrapProviderCandidate {
        stage_id: candidate.stage_id.clone(),
        candidate_dir: candidate.candidate_dir.clone(),
        metadata_digest_blake3: candidate.metadata_digest_blake3.clone(),
        policy_digest_blake3: candidate.policy_digest_blake3.clone(),
    }
}

fn bootstrap_candidate_from_rustc_stage1(
    candidate: &RustSourceProviderRustcStage1ProviderCandidate,
) -> RustSourceProviderBootstrapProviderCandidate {
    RustSourceProviderBootstrapProviderCandidate {
        stage_id: candidate.stage_id.clone(),
        candidate_dir: candidate.candidate_dir.clone(),
        metadata_digest_blake3: candidate.metadata_digest_blake3.clone(),
        policy_digest_blake3: candidate.policy_digest_blake3.clone(),
    }
}

fn rustc_stage1_stage_root(
    materialization: &RustSourceProviderMaterializationPlan,
    stage_id: &str,
    scratch_layout: RustcStage1ScratchLayout,
) -> Result<PathBuf, RustSourceProviderError> {
    match scratch_layout {
        RustcStage1ScratchLayout::TopLevel => Ok(materialization.scratch_dir.clone()),
        RustcStage1ScratchLayout::Scoped => {
            Ok(materialization.scratch_dir.join(RUSTC_STAGE1_CHAIN_DIR).join(safe_source_component(stage_id)?))
        }
    }
}

fn select_next_rustc_stage1_stage<'a>(
    plan: &'a RustSourceProviderBootstrapPlan,
    bootstrap_candidate: &RustSourceProviderBootstrapProviderCandidate,
) -> Result<&'a RustSourceProviderBootstrapStage, RustSourceProviderError> {
    let mut matches = plan.stages.iter().filter(|stage| {
        stage.kind == RustSourceProviderBootstrapStageKind::RustcStage1
            && stage.bootstrap_stage_id == bootstrap_candidate.stage_id
    });
    let Some(stage) = matches.next() else {
        return Err(RustSourceProviderError::Validate(format!(
            "rust source route has no rustc stage1 after '{}'",
            bootstrap_candidate.stage_id
        )));
    };
    if matches.next().is_none() {
        return Ok(stage);
    }
    Err(RustSourceProviderError::Validate(format!(
        "rust source route has multiple rustc stage1 stages after '{}'",
        bootstrap_candidate.stage_id
    )))
}

fn has_next_rustc_stage1_stage(
    plan: &RustSourceProviderBootstrapPlan,
    bootstrap_candidate: &RustSourceProviderBootstrapProviderCandidate,
) -> bool {
    plan.stages.iter().any(|stage| {
        stage.kind == RustSourceProviderBootstrapStageKind::RustcStage1
            && stage.bootstrap_stage_id == bootstrap_candidate.stage_id
    })
}

fn run_rustc_stage1_provider_candidate_chain(
    materialization: &RustSourceProviderMaterializationPlan,
    route: &LoadedRustSourceProviderRoute,
    bootstrap_candidate: &RustSourceProviderBootstrapProviderCandidate,
    verbose: bool,
) -> Result<Vec<RustSourceProviderRustcStage1ProviderCandidateRun>, RustSourceProviderError> {
    debug_assert!(!bootstrap_candidate.stage_id.is_empty());
    let mut current_bootstrap = bootstrap_candidate.clone();
    let mut scratch_layout = RustcStage1ScratchLayout::TopLevel;
    let mut runs = Vec::with_capacity(RUSTC_STAGE1_CHAIN_MAX_STAGES);
    for _ in 0..RUSTC_STAGE1_CHAIN_MAX_STAGES {
        if !has_next_rustc_stage1_stage(&route.plan, &current_bootstrap) {
            break;
        }
        let run =
            run_rustc_stage1_provider_candidate(materialization, route, &current_bootstrap, scratch_layout, verbose)?;
        current_bootstrap = bootstrap_candidate_from_rustc_stage1(&run.candidate);
        scratch_layout = RustcStage1ScratchLayout::Scoped;
        runs.push(run);
    }
    if has_next_rustc_stage1_stage(&route.plan, &current_bootstrap) {
        return Err(RustSourceProviderError::Validate(format!(
            "rust source route has more than {RUSTC_STAGE1_CHAIN_MAX_STAGES} rustc stage1 stages"
        )));
    }
    if runs.is_empty() {
        return Err(RustSourceProviderError::Validate(format!(
            "rust source route has no rustc stage1 after '{}'",
            bootstrap_candidate.stage_id
        )));
    }
    debug_assert!(runs.len() <= RUSTC_STAGE1_CHAIN_MAX_STAGES);
    Ok(runs)
}

fn run_rustc_stage1_provider_candidate(
    materialization: &RustSourceProviderMaterializationPlan,
    route: &LoadedRustSourceProviderRoute,
    bootstrap_candidate: &RustSourceProviderBootstrapProviderCandidate,
    scratch_layout: RustcStage1ScratchLayout,
    verbose: bool,
) -> Result<RustSourceProviderRustcStage1ProviderCandidateRun, RustSourceProviderError> {
    let boundary = prepare_rustc_stage1_boundary(materialization, route, bootstrap_candidate, scratch_layout)?;
    let script_digest = rust_capability(BootstrapEffect::WriteOutput, || write_rustc_stage1_boundary(&boundary))?;
    let sources = acquire_rustc_stage1_sources(&boundary, verbose)?;
    rust_capability(BootstrapEffect::WriteOutput, || write_rustc_stage1_sources_manifest(&boundary, &sources))?;
    let build = run_rustc_stage1_build(&boundary, &script_digest, verbose)?;
    rust_capability(BootstrapEffect::WriteOutput, || write_rustc_stage1_build_manifest(&boundary, &build))?;
    let candidate = rust_capability(BootstrapEffect::WriteOutput, || {
        assemble_rustc_stage1_provider_candidate(&boundary, route, &sources, &build)
    })?;
    let smoke = smoke_rustc_stage1_provider_candidate(&boundary, &candidate)?;
    rust_capability(BootstrapEffect::WriteOutput, || {
        write_rustc_stage1_provider_candidate_manifest(&boundary, &candidate)
    })?;
    Ok(RustSourceProviderRustcStage1ProviderCandidateRun {
        boundary,
        candidate,
        smoke,
    })
}

fn prepare_rustc_final_boundary(
    materialization: &RustSourceProviderMaterializationPlan,
    route: &LoadedRustSourceProviderRoute,
    bootstrap_candidate: &RustSourceProviderBootstrapProviderCandidate,
) -> Result<RustSourceProviderRustcFinalBoundary, RustSourceProviderError> {
    let stage = select_rustc_final_stage(&route.plan, bootstrap_candidate)?;
    validate_rustc_final_outputs(stage)?;
    let sources = sources_for_stage(&route.plan, stage)?;
    let expected_outputs = expected_outputs_for_stage(&route.plan, stage)?;
    let stage_root = materialization.scratch_dir.join(RUSTC_FINAL_DIR);
    debug_assert!(!stage.id.is_empty());
    debug_assert!(!stage_root.as_os_str().is_empty());
    Ok(RustSourceProviderRustcFinalBoundary {
        route_plan_path: route.plan_path.clone(),
        route_plan_digest_blake3: route.plan_digest_blake3.clone(),
        route_policy_digest_blake3: route.validation.policy_digest_blake3.clone(),
        stage_id: stage.id.clone(),
        stage_kind: stage.kind,
        bootstrap_stage_id: stage.bootstrap_stage_id.clone(),
        rust_version: stage.rust_version.clone(),
        host_triple: route.plan.host_triple.clone(),
        target_triple: route.plan.target_triple.clone(),
        source_ids: stage.source_ids.clone(),
        sources,
        expected_outputs,
        bootstrap_provider_candidate_dir: bootstrap_candidate.candidate_dir.clone(),
        bootstrap_provider_metadata_digest_blake3: bootstrap_candidate.metadata_digest_blake3.clone(),
        bootstrap_provider_policy_digest_blake3: bootstrap_candidate.policy_digest_blake3.clone(),
        archive_dir: stage_root.join(RUSTC_FINAL_ARCHIVE_DIR),
        source_dir: stage_root.join(RUSTC_FINAL_SOURCE_DIR),
        build_dir: stage_root.join(RUSTC_FINAL_BUILD_DIR),
        stage_output_dir: stage_root.join(RUSTC_FINAL_OUTPUT_DIR),
        output_dir: materialization.output_dir.clone(),
        plan_path: stage_root.join(RUSTC_FINAL_PLAN_FILE),
        sources_manifest_path: stage_root.join(RUSTC_FINAL_SOURCES_MANIFEST_FILE),
        build_manifest_path: stage_root.join(RUSTC_FINAL_BUILD_MANIFEST_FILE),
        build_log_path: stage_root.join(RUSTC_FINAL_BUILD_LOG_FILE),
        script_path: stage_root.join(RUSTC_FINAL_SCRIPT_FILE),
        provider_candidate_dir: stage_root.join(RUSTC_FINAL_PROVIDER_CANDIDATE_DIR),
        provider_candidate_manifest_path: stage_root.join(RUSTC_FINAL_PROVIDER_CANDIDATE_MANIFEST_FILE),
        provider_candidate_smoke_dir: stage_root.join(RUSTC_FINAL_PROVIDER_CANDIDATE_SMOKE_DIR),
        provider_candidate_smoke_work_dir: stage_root
            .join(RUSTC_FINAL_PROVIDER_CANDIDATE_SMOKE_DIR)
            .join(RUSTC_FINAL_PROVIDER_CANDIDATE_SMOKE_WORK_DIR),
        full_source_context: materialization.full_source_context.clone(),
    })
}

fn select_rustc_final_stage<'a>(
    plan: &'a RustSourceProviderBootstrapPlan,
    bootstrap_candidate: &RustSourceProviderBootstrapProviderCandidate,
) -> Result<&'a RustSourceProviderBootstrapStage, RustSourceProviderError> {
    let mut matches = plan.stages.iter().filter(|stage| {
        stage.kind == RustSourceProviderBootstrapStageKind::RustcFinal
            && stage.bootstrap_stage_id == bootstrap_candidate.stage_id
    });
    let Some(stage) = matches.next() else {
        return Err(RustSourceProviderError::Validate(format!(
            "rust source route has no rustc final stage after '{}'",
            bootstrap_candidate.stage_id
        )));
    };
    if matches.next().is_none() {
        return Ok(stage);
    }
    Err(RustSourceProviderError::Validate(format!(
        "rust source route has multiple rustc final stages after '{}'",
        bootstrap_candidate.stage_id
    )))
}

fn run_rustc_final_provider_candidate(
    materialization: &RustSourceProviderMaterializationPlan,
    route: &LoadedRustSourceProviderRoute,
    bootstrap_candidate: &RustSourceProviderBootstrapProviderCandidate,
    verbose: bool,
) -> Result<RustSourceProviderRustcFinalProviderCandidateRun, RustSourceProviderError> {
    let boundary = prepare_rustc_final_boundary(materialization, route, bootstrap_candidate)?;
    let script_digest = rust_capability(BootstrapEffect::WriteOutput, || write_rustc_final_boundary(&boundary))?;
    let sources = acquire_rustc_final_sources(&boundary, verbose)?;
    rust_capability(BootstrapEffect::WriteOutput, || write_rustc_final_sources_manifest(&boundary, &sources))?;
    let build = run_rustc_final_build(&boundary, &script_digest, verbose)?;
    rust_capability(BootstrapEffect::WriteOutput, || write_rustc_final_build_manifest(&boundary, &build))?;
    let candidate = rust_capability(BootstrapEffect::WriteOutput, || {
        assemble_rustc_final_provider_candidate(&boundary, route, &sources, &build)
    })?;
    let smoke = smoke_rustc_final_provider_candidate(&boundary, &candidate)?;
    rust_capability(BootstrapEffect::WriteOutput, || {
        write_rustc_final_provider_candidate_manifest(&boundary, &candidate, false)
    })?;
    Ok(RustSourceProviderRustcFinalProviderCandidateRun {
        boundary,
        candidate,
        smoke,
    })
}

fn validate_rustc_stage_outputs(
    stage: &RustSourceProviderBootstrapStage,
    label: &str,
    required_roles: &[RustProviderRole],
) -> Result<(), RustSourceProviderError> {
    for &role in required_roles {
        if !stage.outputs.contains(&role) {
            return Err(RustSourceProviderError::Validate(format!(
                "{label} '{}' lacks output role {role:?}",
                stage.id
            )));
        }
    }
    Ok(())
}

fn validate_rustc_stage1_outputs(stage: &RustSourceProviderBootstrapStage) -> Result<(), RustSourceProviderError> {
    validate_rustc_stage_outputs(stage, "rustc stage1", &REQUIRED_RUSTC_STAGE1_OUTPUT_ROLES)
}

fn validate_rustc_final_outputs(stage: &RustSourceProviderBootstrapStage) -> Result<(), RustSourceProviderError> {
    validate_rustc_stage_outputs(stage, "rustc final", &REQUIRED_RUSTC_FINAL_STAGE_OUTPUT_ROLES)
}

fn sources_for_stage(
    plan: &RustSourceProviderBootstrapPlan,
    stage: &RustSourceProviderBootstrapStage,
) -> Result<Vec<RustSourceProviderBootstrapSource>, RustSourceProviderError> {
    let mut sources = Vec::with_capacity(stage.source_ids.len());
    for source_id in &stage.source_ids {
        let Some(source) = plan.sources.iter().find(|source| &source.id == source_id) else {
            return Err(RustSourceProviderError::Validate(format!(
                "stage '{}' references unknown source_id '{source_id}'",
                stage.id
            )));
        };
        sources.push(source.clone());
    }
    Ok(sources)
}

fn expected_outputs_for_stage(
    plan: &RustSourceProviderBootstrapPlan,
    stage: &RustSourceProviderBootstrapStage,
) -> Result<Vec<RustSourceProviderBootstrapOutput>, RustSourceProviderError> {
    let mut outputs = Vec::with_capacity(stage.outputs.len());
    for role in &stage.outputs {
        let Some(output) = plan.final_outputs.iter().find(|output| output.role == *role) else {
            return Err(RustSourceProviderError::Validate(format!(
                "first mrustc stage '{}' has no output path for role {role:?}",
                stage.id
            )));
        };
        outputs.push(output.clone());
    }
    outputs.sort_by_key(|output| (output.role, output.path.clone()));
    Ok(outputs)
}

fn write_first_stage_boundary(
    boundary: &RustSourceProviderFirstStageBoundary,
) -> Result<blake3::Hash, RustSourceProviderError> {
    fs::create_dir_all(&boundary.archive_dir)
        .map_err(|err| RustSourceProviderError::Read(format!("create {}: {err}", boundary.archive_dir.display())))?;
    fs::create_dir_all(&boundary.source_dir)
        .map_err(|err| RustSourceProviderError::Read(format!("create {}: {err}", boundary.source_dir.display())))?;
    fs::create_dir_all(&boundary.build_dir)
        .map_err(|err| RustSourceProviderError::Read(format!("create {}: {err}", boundary.build_dir.display())))?;
    let plan_bytes = first_stage_boundary_manifest(boundary)?;
    fs::write(&boundary.plan_path, plan_bytes).map_err(|err| {
        RustSourceProviderError::Read(format!("write first stage plan {}: {err}", boundary.plan_path.display()))
    })?;
    let script = first_stage_boundary_script(boundary)?;
    let script_digest = blake3::hash(script.as_bytes());
    fs::write(&boundary.script_path, script).map_err(|err| {
        RustSourceProviderError::Read(format!("write first stage script {}: {err}", boundary.script_path.display()))
    })?;
    make_executable(&boundary.script_path)?;
    Ok(script_digest)
}

fn write_rustc_stage_boundary_files(
    boundary: &RustSourceProviderRustcStageBoundary,
    stage_label: &str,
    manifest: &serde_json::Value,
    script: &str,
) -> Result<blake3::Hash, RustSourceProviderError> {
    for dir in [&boundary.archive_dir, &boundary.source_dir, &boundary.build_dir] {
        fs::create_dir_all(dir)
            .map_err(|err| RustSourceProviderError::Read(format!("create {}: {err}", dir.display())))?;
    }
    let plan_label = format!("{stage_label} plan");
    write_json_pretty(&boundary.plan_path, manifest, &plan_label)?;
    let script_digest = blake3::hash(script.as_bytes());
    fs::write(&boundary.script_path, script).map_err(|err| {
        RustSourceProviderError::Read(format!("write {stage_label} script {}: {err}", boundary.script_path.display()))
    })?;
    make_executable(&boundary.script_path)?;
    Ok(script_digest)
}

fn should_retry_generated_script_launch(error: &std::io::Error, attempt: u32) -> bool {
    debug_assert!(attempt > 0);
    debug_assert!(attempt <= GENERATED_SCRIPT_LAUNCH_MAX_ATTEMPTS);
    if attempt >= GENERATED_SCRIPT_LAUNCH_MAX_ATTEMPTS {
        return false;
    }
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ETXTBSY)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

fn should_retry_smoke_process_output(output: &Output, attempt: u32) -> bool {
    debug_assert!(attempt > 0);
    debug_assert!(attempt <= GENERATED_SCRIPT_LAUNCH_MAX_ATTEMPTS);
    if attempt >= GENERATED_SCRIPT_LAUNCH_MAX_ATTEMPTS {
        return false;
    }
    let shell_rejected_exec = output.status.code() == Some(SHELL_COMMAND_NOT_EXECUTABLE_EXIT_CODE);
    let text_file_busy = String::from_utf8_lossy(&output.stderr).contains(TEXT_FILE_BUSY_MESSAGE);
    shell_rejected_exec && text_file_busy
}

fn run_smoke_rustc_with_bounded_launch_retry(rustc_path: &Path, rustc_args: &[OsString]) -> std::io::Result<Output> {
    debug_assert!(!rustc_path.as_os_str().is_empty());
    debug_assert!(!rustc_args.is_empty());
    for attempt in 1..=GENERATED_SCRIPT_LAUNCH_MAX_ATTEMPTS {
        let result = rust_io_capability(BootstrapEffect::SmokeProvider, || {
            Command::new(rustc_path).env_clear().args(rustc_args).output()
        });
        match result {
            Ok(output) if should_retry_smoke_process_output(&output, attempt) => {
                std::thread::sleep(Duration::from_millis(GENERATED_SCRIPT_LAUNCH_RETRY_DELAY_MS));
            }
            Ok(output) => return Ok(output),
            Err(error) if should_retry_generated_script_launch(&error, attempt) => {
                std::thread::sleep(Duration::from_millis(GENERATED_SCRIPT_LAUNCH_RETRY_DELAY_MS));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the final bounded smoke launch attempt must return an output or error")
}

fn generated_script_command(script_path: &Path, interpreter: Option<&Path>) -> Command {
    match interpreter {
        Some(interpreter) => {
            let mut command = Command::new(interpreter);
            command.arg(script_path);
            command
        }
        None => Command::new(script_path),
    }
}

fn run_generated_script_with_log(
    script_path: &Path,
    log_path: &Path,
    full_source_context: Option<&FullSourceRustExecutionContext>,
    expected_script_digest_blake3: &blake3::Hash,
) -> Result<ExitStatus, RustSourceProviderError> {
    if script_path == log_path {
        return Err(RustSourceProviderError::Build("generated script path and build log path must differ".to_string()));
    }
    debug_assert_ne!(script_path, log_path);
    let observed_script_digest_blake3 = rust_capability(BootstrapEffect::ReadInput, || file_blake3_hash(script_path))?;
    if observed_script_digest_blake3 != *expected_script_digest_blake3 {
        return Err(RustSourceProviderError::Build(format!(
            "generated Rust stage script differs from producer-rendered bytes: {}",
            script_path.display()
        )));
    }
    let interpreter = full_source_context.map(|context| full_source_busybox_applet_path(context, "sh")).transpose()?;
    let log = rust_capability(BootstrapEffect::WriteOutput, || {
        File::create(log_path)
            .map_err(|err| RustSourceProviderError::Build(format!("create {}: {err}", log_path.display())))
    })?;
    for attempt in 1..=GENERATED_SCRIPT_LAUNCH_MAX_ATTEMPTS {
        let stdout = log
            .try_clone()
            .map_err(|err| RustSourceProviderError::Build(format!("clone {}: {err}", log_path.display())))?;
        let stderr = log
            .try_clone()
            .map_err(|err| RustSourceProviderError::Build(format!("clone {}: {err}", log_path.display())))?;
        let mut command = generated_script_command(script_path, interpreter.as_deref());
        if full_source_context.is_some() {
            command.env_clear();
        }
        match rust_io_capability(BootstrapEffect::MaterializeProvider, || {
            command.stdout(stdout).stderr(stderr).status()
        }) {
            Ok(status) => return Ok(status),
            Err(error) if should_retry_generated_script_launch(&error, attempt) => {
                std::thread::sleep(Duration::from_millis(GENERATED_SCRIPT_LAUNCH_RETRY_DELAY_MS));
            }
            Err(error) => {
                return Err(RustSourceProviderError::Build(format!("launch {}: {error}", script_path.display())));
            }
        }
    }
    Err(RustSourceProviderError::Build(format!(
        "launch {} exhausted bounded retry attempts",
        script_path.display()
    )))
}

fn execute_rustc_stage_build(
    boundary: &RustSourceProviderRustcStageBoundary,
    stage_label: &str,
    log_prefix: &str,
    expected_script_digest_blake3: &blake3::Hash,
    verbose: bool,
) -> Result<(), RustSourceProviderError> {
    rust_capability(BootstrapEffect::ReadInput, || {
        validate_rustc_stage_build_inputs(
            stage_label,
            &boundary.script_path,
            &boundary.sources_manifest_path,
            &boundary.bootstrap_provider_candidate_dir,
        )
    })?;
    rust_capability(BootstrapEffect::WriteOutput, || prepare_empty_provider_candidate_dir(&boundary.stage_output_dir))?;
    if verbose {
        eprintln!("  {log_prefix}_build_script: {}", boundary.script_path.display());
        eprintln!("  {log_prefix}_build_log: {}", boundary.build_log_path.display());
    }
    let status = run_generated_script_with_log(
        &boundary.script_path,
        &boundary.build_log_path,
        boundary.full_source_context.as_ref(),
        expected_script_digest_blake3,
    )?;
    if !status.success() {
        let log_tail = fs::read(&boundary.build_log_path)
            .map(|bytes| bounded_output_text(&bytes))
            .unwrap_or_else(|err| format!("<failed to read build log: {err}>"));
        return Err(RustSourceProviderError::Build(format!(
            "{stage_label} build failed with status {status}; log={}; tail={log_tail:?}",
            boundary.build_log_path.display()
        )));
    }
    Ok(())
}

fn run_rustc_stage1_build(
    boundary: &RustSourceProviderRustcStage1Boundary,
    expected_script_digest_blake3: &blake3::Hash,
    verbose: bool,
) -> Result<RustSourceProviderRustcStage1Build, RustSourceProviderError> {
    execute_rustc_stage_build(boundary, "rustc stage1", "rustc_stage1", expected_script_digest_blake3, verbose)?;
    rustc_stage1_build_from_outputs(boundary)
}

fn validate_rustc_stage_build_inputs(
    stage_label: &str,
    script_path: &Path,
    sources_manifest_path: &Path,
    bootstrap_provider_candidate_dir: &Path,
) -> Result<(), RustSourceProviderError> {
    if !script_path.is_file() {
        return Err(RustSourceProviderError::Build(format!(
            "{stage_label} script {} is missing",
            script_path.display()
        )));
    }
    if !sources_manifest_path.is_file() {
        return Err(RustSourceProviderError::Build(format!(
            "{stage_label} source manifest {} is missing",
            sources_manifest_path.display()
        )));
    }
    if !bootstrap_provider_candidate_dir.join(RUST_SOURCE_PROVIDER_METADATA_PATH).is_file() {
        return Err(RustSourceProviderError::Build(format!(
            "bootstrap provider candidate metadata is missing under {}",
            bootstrap_provider_candidate_dir.display()
        )));
    }
    debug_assert!(script_path.is_file());
    debug_assert!(sources_manifest_path.is_file());
    Ok(())
}

fn run_rustc_final_build(
    boundary: &RustSourceProviderRustcFinalBoundary,
    expected_script_digest_blake3: &blake3::Hash,
    verbose: bool,
) -> Result<RustSourceProviderRustcFinalBuild, RustSourceProviderError> {
    execute_rustc_stage_build(boundary, "rustc final", "rustc_final", expected_script_digest_blake3, verbose)?;
    rustc_final_build_from_outputs(boundary)
}

fn rustc_stage1_build_from_outputs(
    boundary: &RustSourceProviderRustcStage1Boundary,
) -> Result<RustSourceProviderRustcStage1Build, RustSourceProviderError> {
    let rustc_path = boundary.stage_output_dir.join(PROVIDER_RUSTC_RELATIVE_PATH);
    let cargo_path = boundary.stage_output_dir.join(PROVIDER_CARGO_RELATIVE_PATH);
    let host_rustlib_path = boundary.stage_output_dir.join(provider_rustlib_relative_path(&boundary.host_triple));
    let target_rustlib_path = boundary.stage_output_dir.join(provider_rustlib_relative_path(&boundary.target_triple));
    validate_first_stage_build_product(&rustc_path, PROVIDER_RUSTC_RELATIVE_PATH)?;
    validate_first_stage_build_product(&cargo_path, PROVIDER_CARGO_RELATIVE_PATH)?;
    validate_first_stage_build_product(&host_rustlib_path, "rustc stage1 host rustlib")?;
    validate_first_stage_build_product(&target_rustlib_path, "rustc stage1 target rustlib")?;
    debug_assert!(rustc_path.is_file());
    debug_assert!(target_rustlib_path.exists());
    Ok(RustSourceProviderRustcStage1Build {
        stage_id: boundary.stage_id.clone(),
        plan_digest_blake3: file_digest_blake3(&boundary.plan_path)?,
        script_path: boundary.script_path.clone(),
        script_digest_blake3: file_digest_blake3(&boundary.script_path)?,
        parallel_job_count: RUST_BOOTSTRAP_JOB_COUNT,
        log_path: boundary.build_log_path.clone(),
        stage_output_digest_blake3: content_digest_blake3(&boundary.stage_output_dir)?,
        stage_output_dir: boundary.stage_output_dir.clone(),
        rustc_digest_blake3: file_digest_blake3(&rustc_path)?,
        cargo_digest_blake3: file_digest_blake3(&cargo_path)?,
        host_rustlib_digest_blake3: content_digest_blake3(&host_rustlib_path)?,
        target_rustlib_digest_blake3: content_digest_blake3(&target_rustlib_path)?,
        rustc_path,
        cargo_path,
        host_rustlib_path,
        target_rustlib_path,
    })
}

fn rustc_final_build_from_outputs(
    boundary: &RustSourceProviderRustcFinalBoundary,
) -> Result<RustSourceProviderRustcFinalBuild, RustSourceProviderError> {
    let rustc_path = boundary.stage_output_dir.join(PROVIDER_RUSTC_RELATIVE_PATH);
    let cargo_path = boundary.stage_output_dir.join(PROVIDER_CARGO_RELATIVE_PATH);
    let rustdoc_path = boundary.stage_output_dir.join(PROVIDER_RUSTDOC_RELATIVE_PATH);
    let host_rustlib_path = boundary.stage_output_dir.join(provider_rustlib_relative_path(&boundary.host_triple));
    let target_rustlib_path = boundary.stage_output_dir.join(provider_rustlib_relative_path(&boundary.target_triple));
    validate_first_stage_build_product(&rustc_path, PROVIDER_RUSTC_RELATIVE_PATH)?;
    validate_first_stage_build_product(&cargo_path, PROVIDER_CARGO_RELATIVE_PATH)?;
    validate_first_stage_build_product(&rustdoc_path, PROVIDER_RUSTDOC_RELATIVE_PATH)?;
    validate_first_stage_build_product(&host_rustlib_path, "rustc final host rustlib")?;
    validate_first_stage_build_product(&target_rustlib_path, "rustc final target rustlib")?;
    debug_assert!(rustc_path.is_file());
    debug_assert!(target_rustlib_path.exists());
    Ok(RustSourceProviderRustcFinalBuild {
        stage_id: boundary.stage_id.clone(),
        plan_digest_blake3: file_digest_blake3(&boundary.plan_path)?,
        script_path: boundary.script_path.clone(),
        script_digest_blake3: file_digest_blake3(&boundary.script_path)?,
        parallel_job_count: RUST_BOOTSTRAP_JOB_COUNT,
        log_path: boundary.build_log_path.clone(),
        stage_output_dir: boundary.stage_output_dir.clone(),
        stage_output_digest_blake3: content_digest_blake3(&boundary.stage_output_dir)?,
        rustc_digest_blake3: file_digest_blake3(&rustc_path)?,
        cargo_digest_blake3: file_digest_blake3(&cargo_path)?,
        rustdoc_digest_blake3: file_digest_blake3(&rustdoc_path)?,
        host_rustlib_digest_blake3: content_digest_blake3(&host_rustlib_path)?,
        target_rustlib_digest_blake3: content_digest_blake3(&target_rustlib_path)?,
        rustc_path,
        cargo_path,
        rustdoc_path,
        host_rustlib_path,
        target_rustlib_path,
    })
}

fn write_rustc_stage1_build_manifest(
    boundary: &RustSourceProviderRustcStage1Boundary,
    build: &RustSourceProviderRustcStage1Build,
) -> Result<(), RustSourceProviderError> {
    let patch_plan = rustc_stage1_patch_plan(boundary)?;
    let manifest = serde_json::json!({
        "schema": RUSTC_STAGE1_BUILD_MANIFEST_SCHEMA,
        "stage_id": boundary.stage_id,
        "bootstrap_stage_id": boundary.bootstrap_stage_id,
        "route_plan_digest_blake3": boundary.route_plan_digest_blake3,
        "route_policy_digest_blake3": boundary.route_policy_digest_blake3,
        "bootstrap_provider_candidate": {
            "path": boundary.bootstrap_provider_candidate_dir.display().to_string(),
            "metadata_digest_blake3": boundary.bootstrap_provider_metadata_digest_blake3,
            "policy_digest_blake3": boundary.bootstrap_provider_policy_digest_blake3,
        },
        "patch_plan": patch_plan,
        "build": build,
        "next_blocked_reason": RUST_SOURCE_PROVIDER_BLOCKED_REASON,
    });
    write_json_pretty(&boundary.build_manifest_path, &manifest, "rustc stage1 build manifest")
}

fn write_rustc_final_build_manifest(
    boundary: &RustSourceProviderRustcFinalBoundary,
    build: &RustSourceProviderRustcFinalBuild,
) -> Result<(), RustSourceProviderError> {
    let patch_plan = rustc_final_patch_plan(boundary)?;
    debug_assert_eq!(boundary.stage_id, build.stage_id);
    debug_assert!(!boundary.build_manifest_path.as_os_str().is_empty());
    let manifest = serde_json::json!({
        "schema": RUSTC_FINAL_BUILD_MANIFEST_SCHEMA,
        "stage_id": boundary.stage_id,
        "bootstrap_stage_id": boundary.bootstrap_stage_id,
        "route_plan_digest_blake3": boundary.route_plan_digest_blake3,
        "route_policy_digest_blake3": boundary.route_policy_digest_blake3,
        "bootstrap_provider_candidate": {
            "path": boundary.bootstrap_provider_candidate_dir.display().to_string(),
            "metadata_digest_blake3": boundary.bootstrap_provider_metadata_digest_blake3,
            "policy_digest_blake3": boundary.bootstrap_provider_policy_digest_blake3,
        },
        "patch_plan": patch_plan,
        "build": build,
        "candidate_only": true,
        "next_blocked_reason": RUST_SOURCE_PROVIDER_BLOCKED_REASON,
    });
    write_json_pretty(&boundary.build_manifest_path, &manifest, "rustc final build manifest")
}

fn assemble_rustc_stage1_provider_candidate(
    boundary: &RustSourceProviderRustcStage1Boundary,
    route: &LoadedRustSourceProviderRoute,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
    build: &RustSourceProviderRustcStage1Build,
) -> Result<RustSourceProviderRustcStage1ProviderCandidate, RustSourceProviderError> {
    validate_rustc_stage1_candidate_request(boundary, sources, build)?;
    debug_assert_eq!(sources.len(), boundary.sources.len());
    debug_assert_ne!(boundary.provider_candidate_dir, boundary.output_dir);
    let runtime_loader = select_rustc_stage_runtime_loader(
        &build.stage_output_dir,
        &boundary.build_dir,
        &boundary.host_triple,
        RUSTC_STAGE1_DYNAMIC_TOOL_SPECS,
    )?;
    prepare_empty_provider_candidate_dir(&boundary.provider_candidate_dir)?;
    copy_provider_prefix(&build.stage_output_dir, &boundary.provider_candidate_dir)?;
    wrap_rustc_stage_provider_dynamic_tools(
        &boundary.provider_candidate_dir,
        &runtime_loader,
        &boundary.host_triple,
        RUSTC_STAGE1_DYNAMIC_TOOL_SPECS,
    )?;
    let source_identities = rustc_stage1_provider_source_identities(boundary, sources)?;
    let artifact_source_id = rustc_stage1_artifact_source_id(boundary)?;
    let receipt_artifacts = rustc_stage1_provider_receipt_artifacts(&boundary.provider_candidate_dir, route)?;
    let receipt = rustc_stage1_provider_receipt(boundary, route, build, &source_identities, &receipt_artifacts)?;
    let receipt_path = boundary.provider_candidate_dir.join(RUSTC_STAGE1_PROVIDER_RECEIPT_RELATIVE_PATH);
    write_json_pretty(&receipt_path, &receipt, "rustc stage1 provider receipt")?;
    let receipt_digest_blake3 = file_digest_blake3(&receipt_path)?;
    let metadata = rustc_stage1_provider_metadata(RustProviderMetadataInput {
        route,
        sources: &source_identities,
        artifacts: RustProviderArtifactsInput {
            receipt_artifacts: &receipt_artifacts,
            receipt_digest_blake3: &receipt_digest_blake3,
            artifact_source_id: &artifact_source_id,
        },
    });
    let metadata_path = boundary.provider_candidate_dir.join(RUST_SOURCE_PROVIDER_METADATA_PATH);
    write_json_pretty(&metadata_path, &metadata, "rustc stage1 provider metadata")?;
    let validation = validate_materialized_rust_source_provider(&boundary.provider_candidate_dir)?;
    Ok(RustSourceProviderRustcStage1ProviderCandidate {
        stage_id: boundary.stage_id.clone(),
        candidate_dir: boundary.provider_candidate_dir.clone(),
        metadata_path,
        metadata_digest_blake3: validation.metadata_digest_blake3,
        policy_digest_blake3: validation.validation.policy_digest_blake3,
        artifact_count: validation.validation.artifact_count,
        source_count: validation.validation.source_count,
        receipt_count: validation.validation.receipt_count,
    })
}

fn smoke_rustc_stage1_provider_candidate(
    boundary: &RustSourceProviderRustcStage1Boundary,
    candidate: &RustSourceProviderRustcStage1ProviderCandidate,
) -> Result<RustSourceProviderSmokeEvidence, RustSourceProviderError> {
    let validation = validate_materialized_rust_source_provider(&candidate.candidate_dir)?;
    let smoke = smoke_rust_source_provider(&candidate.candidate_dir, &boundary.provider_candidate_smoke_work_dir)?;
    persist_rust_source_provider_smoke_evidence(&boundary.provider_candidate_smoke_dir, &smoke, &validation)
}

fn validate_rustc_stage1_candidate_request(
    boundary: &RustSourceProviderRustcStage1Boundary,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
    build: &RustSourceProviderRustcStage1Build,
) -> Result<(), RustSourceProviderError> {
    if sources.len() != boundary.sources.len() {
        return Err(RustSourceProviderError::Validate("rustc stage1 candidate source count mismatch".to_string()));
    }
    if build.stage_id != boundary.stage_id {
        return Err(RustSourceProviderError::Validate(format!(
            "rustc stage1 candidate build stage expected {}, got {}",
            boundary.stage_id, build.stage_id
        )));
    }
    if boundary.provider_candidate_dir == boundary.output_dir {
        return Err(RustSourceProviderError::Validate(
            "rustc stage1 provider candidate must not be the final output dir".to_string(),
        ));
    }
    validate_first_stage_build_product(&build.stage_output_dir, RUSTC_STAGE1_OUTPUT_DIR)
}

fn assemble_rustc_final_provider_candidate(
    boundary: &RustSourceProviderRustcFinalBoundary,
    route: &LoadedRustSourceProviderRoute,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
    build: &RustSourceProviderRustcFinalBuild,
) -> Result<RustSourceProviderRustcFinalProviderCandidate, RustSourceProviderError> {
    validate_rustc_final_candidate_request(boundary, sources, build)?;
    debug_assert_eq!(sources.len(), boundary.sources.len());
    debug_assert_ne!(boundary.provider_candidate_dir, boundary.output_dir);
    let runtime_loader = select_rustc_stage_runtime_loader(
        &build.stage_output_dir,
        &boundary.build_dir,
        &boundary.host_triple,
        RUSTC_FINAL_DYNAMIC_TOOL_SPECS,
    )?;
    prepare_empty_provider_candidate_dir(&boundary.provider_candidate_dir)?;
    copy_provider_prefix(&build.stage_output_dir, &boundary.provider_candidate_dir)?;
    wrap_rustc_stage_provider_dynamic_tools(
        &boundary.provider_candidate_dir,
        &runtime_loader,
        &boundary.host_triple,
        RUSTC_FINAL_DYNAMIC_TOOL_SPECS,
    )?;
    let source_identities = rustc_final_provider_source_identities(boundary, sources)?;
    let artifact_source_id = rustc_final_artifact_source_id(boundary)?;
    let receipt_artifacts = rustc_final_provider_receipt_artifacts(&boundary.provider_candidate_dir, route)?;
    let receipt = rustc_final_provider_receipt(boundary, route, build, &source_identities, &receipt_artifacts)?;
    let receipt_path = boundary.provider_candidate_dir.join(RUSTC_FINAL_PROVIDER_RECEIPT_RELATIVE_PATH);
    write_json_pretty(&receipt_path, &receipt, "rustc final provider receipt")?;
    let receipt_digest_blake3 = file_digest_blake3(&receipt_path)?;
    let metadata = rustc_final_provider_metadata(RustProviderMetadataInput {
        route,
        sources: &source_identities,
        artifacts: RustProviderArtifactsInput {
            receipt_artifacts: &receipt_artifacts,
            receipt_digest_blake3: &receipt_digest_blake3,
            artifact_source_id: &artifact_source_id,
        },
    });
    let metadata_path = boundary.provider_candidate_dir.join(RUST_SOURCE_PROVIDER_METADATA_PATH);
    write_json_pretty(&metadata_path, &metadata, "rustc final provider metadata")?;
    let validation = validate_materialized_rust_source_provider(&boundary.provider_candidate_dir)?;
    Ok(RustSourceProviderRustcFinalProviderCandidate {
        stage_id: boundary.stage_id.clone(),
        candidate_dir: boundary.provider_candidate_dir.clone(),
        metadata_path,
        metadata_digest_blake3: validation.metadata_digest_blake3,
        policy_digest_blake3: validation.validation.policy_digest_blake3,
        artifact_count: validation.validation.artifact_count,
        source_count: validation.validation.source_count,
        receipt_count: validation.validation.receipt_count,
    })
}

fn smoke_rustc_final_provider_candidate(
    boundary: &RustSourceProviderRustcFinalBoundary,
    candidate: &RustSourceProviderRustcFinalProviderCandidate,
) -> Result<RustSourceProviderSmokeEvidence, RustSourceProviderError> {
    let validation = validate_materialized_rust_source_provider(&candidate.candidate_dir)?;
    let smoke = smoke_rust_source_provider(&candidate.candidate_dir, &boundary.provider_candidate_smoke_work_dir)?;
    persist_rust_source_provider_smoke_evidence(&boundary.provider_candidate_smoke_dir, &smoke, &validation)
}

fn validate_rustc_final_candidate_request(
    boundary: &RustSourceProviderRustcFinalBoundary,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
    build: &RustSourceProviderRustcFinalBuild,
) -> Result<(), RustSourceProviderError> {
    if sources.len() != boundary.sources.len() {
        return Err(RustSourceProviderError::Validate("rustc final candidate source count mismatch".to_string()));
    }
    if build.stage_id != boundary.stage_id {
        return Err(RustSourceProviderError::Validate(format!(
            "rustc final candidate build stage expected {}, got {}",
            boundary.stage_id, build.stage_id
        )));
    }
    if boundary.provider_candidate_dir == boundary.output_dir {
        return Err(RustSourceProviderError::Validate(
            "rustc final provider candidate must not be the final output dir".to_string(),
        ));
    }
    validate_first_stage_build_product(&build.stage_output_dir, RUSTC_FINAL_OUTPUT_DIR)
}

fn run_first_stage_build(
    boundary: &RustSourceProviderFirstStageBoundary,
    expected_script_digest_blake3: &blake3::Hash,
    verbose: bool,
) -> Result<RustSourceProviderFirstStageBuild, RustSourceProviderError> {
    let build_sources = first_stage_build_sources(boundary)?;
    rust_capability(BootstrapEffect::ReadInput, || validate_first_stage_build_inputs(&build_sources))?;
    if verbose {
        eprintln!("  first_stage_build_script: {}", boundary.script_path.display());
        eprintln!("  first_stage_build_log: {}", boundary.build_log_path.display());
    }
    let status = run_generated_script_with_log(
        &boundary.script_path,
        &boundary.build_log_path,
        boundary.full_source_context.as_ref(),
        expected_script_digest_blake3,
    )?;
    if !status.success() {
        let log_tail = fs::read(&boundary.build_log_path)
            .map(|bytes| bounded_output_text(&bytes))
            .unwrap_or_else(|err| format!("<failed to read build log: {err}>"));
        return Err(RustSourceProviderError::Build(format!(
            "first-stage mrustc/minicargo build failed with status {status}; log={}; tail={log_tail:?}",
            boundary.build_log_path.display()
        )));
    }
    let mrustc_path = build_sources.mrustc_path.join(FIRST_STAGE_MRUSTC_BINARY);
    let minicargo_path = build_sources.mrustc_path.join(FIRST_STAGE_MINICARGO_BINARY);
    let translated_rustc_path = build_sources.mrustc_path.join(FIRST_STAGE_TRANSLATED_RUSTC_BINARY);
    let translated_cargo_path = build_sources.mrustc_path.join(FIRST_STAGE_TRANSLATED_CARGO_BINARY);
    let prefix_path = build_sources.mrustc_path.join(FIRST_STAGE_PREFIX_DIR);
    let prefix_rustlib_path = prefix_path.join("lib/rustlib").join(&boundary.host_triple).join("lib");
    let target_prefix_rustlib_path = prefix_path.join("lib/rustlib").join(&boundary.target_triple).join("lib");
    validate_first_stage_build_product(&mrustc_path, FIRST_STAGE_MRUSTC_BINARY)?;
    validate_first_stage_build_product(&minicargo_path, FIRST_STAGE_MINICARGO_BINARY)?;
    validate_first_stage_build_product(&translated_rustc_path, FIRST_STAGE_TRANSLATED_RUSTC_BINARY)?;
    validate_first_stage_build_product(&translated_cargo_path, FIRST_STAGE_TRANSLATED_CARGO_BINARY)?;
    validate_first_stage_build_product(&prefix_path, FIRST_STAGE_PREFIX_DIR)?;
    validate_first_stage_build_product(&prefix_rustlib_path, "prefix host rustlib")?;
    validate_first_stage_build_product(&target_prefix_rustlib_path, "prefix target rustlib")?;
    debug_assert!(mrustc_path.is_file());
    debug_assert!(target_prefix_rustlib_path.exists());
    Ok(RustSourceProviderFirstStageBuild {
        stage_id: boundary.stage_id.clone(),
        plan_digest_blake3: file_digest_blake3(&boundary.plan_path)?,
        script_path: boundary.script_path.clone(),
        script_digest_blake3: file_digest_blake3(&boundary.script_path)?,
        parallel_job_count: FIRST_STAGE_JOB_COUNT,
        log_path: boundary.build_log_path.clone(),
        mrustc_digest_blake3: file_digest_blake3(&mrustc_path)?,
        minicargo_digest_blake3: file_digest_blake3(&minicargo_path)?,
        translated_rustc_digest_blake3: file_digest_blake3(&translated_rustc_path)?,
        translated_cargo_digest_blake3: file_digest_blake3(&translated_cargo_path)?,
        prefix_digest_blake3: content_digest_blake3(&prefix_path)?,
        prefix_rustlib_digest_blake3: content_digest_blake3(&prefix_rustlib_path)?,
        target_prefix_rustlib_digest_blake3: content_digest_blake3(&target_prefix_rustlib_path)?,
        mrustc_path,
        minicargo_path,
        translated_rustc_path,
        translated_cargo_path,
        prefix_path,
        prefix_rustlib_path,
        target_prefix_rustlib_path,
    })
}

fn write_first_stage_build_manifest(
    boundary: &RustSourceProviderFirstStageBoundary,
    build: &RustSourceProviderFirstStageBuild,
) -> Result<(), RustSourceProviderError> {
    let patch_plan = first_stage_patch_plan(boundary)?;
    debug_assert_eq!(boundary.stage_id, build.stage_id);
    debug_assert!(!boundary.build_manifest_path.as_os_str().is_empty());
    let manifest = serde_json::json!({
        "schema": FIRST_STAGE_BUILD_MANIFEST_SCHEMA,
        "stage_id": boundary.stage_id,
        "route_plan_digest_blake3": boundary.route_plan_digest_blake3,
        "route_policy_digest_blake3": boundary.route_policy_digest_blake3,
        "patch_plan": patch_plan,
        "build": build,
        "next_blocked_reason": RUST_SOURCE_PROVIDER_BLOCKED_REASON,
    });
    let bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|err| RustSourceProviderError::Parse(format!("serialize first stage build manifest: {err}")))?;
    fs::write(&boundary.build_manifest_path, bytes).map_err(|err| {
        RustSourceProviderError::Read(format!(
            "write first stage build manifest {}: {err}",
            boundary.build_manifest_path.display()
        ))
    })
}

fn assemble_first_stage_provider_candidate(
    boundary: &RustSourceProviderFirstStageBoundary,
    route: &LoadedRustSourceProviderRoute,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
    build: &RustSourceProviderFirstStageBuild,
) -> Result<RustSourceProviderFirstStageProviderCandidate, RustSourceProviderError> {
    validate_first_stage_candidate_request(boundary, sources, build)?;
    debug_assert_eq!(sources.len(), boundary.sources.len());
    debug_assert_ne!(boundary.provider_candidate_dir, boundary.output_dir);
    prepare_empty_provider_candidate_dir(&boundary.provider_candidate_dir)?;
    copy_provider_prefix(&build.prefix_path, &boundary.provider_candidate_dir)?;
    install_first_stage_proc_macro_capable_rustc(boundary, build)?;
    normalize_first_stage_provider_wrappers(&boundary.provider_candidate_dir, &boundary.host_triple)?;
    let source_identities = first_stage_provider_source_identities(boundary, sources)?;
    let build_sources = first_stage_build_sources(boundary)?;
    let artifact_source_id = build_sources.rust_id;
    let receipt_artifacts = first_stage_provider_receipt_artifacts(&boundary.provider_candidate_dir, route)?;
    let receipt = first_stage_provider_receipt(boundary, route, build, &source_identities, &receipt_artifacts)?;
    let receipt_path = boundary.provider_candidate_dir.join(FIRST_STAGE_PROVIDER_RECEIPT_RELATIVE_PATH);
    write_json_pretty(&receipt_path, &receipt, "first-stage provider receipt")?;
    let receipt_digest_blake3 = file_digest_blake3(&receipt_path)?;
    let metadata = first_stage_provider_metadata(RustProviderMetadataInput {
        route,
        sources: &source_identities,
        artifacts: RustProviderArtifactsInput {
            receipt_artifacts: &receipt_artifacts,
            receipt_digest_blake3: &receipt_digest_blake3,
            artifact_source_id: &artifact_source_id,
        },
    });
    let metadata_path = boundary.provider_candidate_dir.join(RUST_SOURCE_PROVIDER_METADATA_PATH);
    write_json_pretty(&metadata_path, &metadata, "first-stage provider metadata")?;
    let validation = validate_materialized_rust_source_provider(&boundary.provider_candidate_dir)?;
    Ok(RustSourceProviderFirstStageProviderCandidate {
        stage_id: boundary.stage_id.clone(),
        candidate_dir: boundary.provider_candidate_dir.clone(),
        metadata_path,
        metadata_digest_blake3: validation.metadata_digest_blake3,
        policy_digest_blake3: validation.validation.policy_digest_blake3,
        artifact_count: validation.validation.artifact_count,
        source_count: validation.validation.source_count,
        receipt_count: validation.validation.receipt_count,
    })
}

fn smoke_first_stage_provider_candidate(
    boundary: &RustSourceProviderFirstStageBoundary,
    candidate: &RustSourceProviderFirstStageProviderCandidate,
) -> Result<RustSourceProviderSmokeEvidence, RustSourceProviderError> {
    let validation = validate_materialized_rust_source_provider(&candidate.candidate_dir)?;
    let smoke = smoke_rust_source_provider(&candidate.candidate_dir, &boundary.provider_candidate_smoke_work_dir)?;
    persist_rust_source_provider_smoke_evidence(&boundary.provider_candidate_smoke_dir, &smoke, &validation)
}

fn validate_first_stage_candidate_request(
    boundary: &RustSourceProviderFirstStageBoundary,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
    build: &RustSourceProviderFirstStageBuild,
) -> Result<(), RustSourceProviderError> {
    if sources.len() != boundary.sources.len() {
        return Err(RustSourceProviderError::Validate("first-stage candidate source count mismatch".to_string()));
    }
    if build.stage_id != boundary.stage_id {
        return Err(RustSourceProviderError::Validate(format!(
            "first-stage candidate build stage expected {}, got {}",
            boundary.stage_id, build.stage_id
        )));
    }
    if boundary.provider_candidate_dir == boundary.output_dir {
        return Err(RustSourceProviderError::Validate(
            "provider candidate must not be the final output dir".to_string(),
        ));
    }
    validate_first_stage_build_product(&build.prefix_path, FIRST_STAGE_PREFIX_DIR)
}

fn prepare_empty_provider_candidate_dir(path: &Path) -> Result<(), RustSourceProviderError> {
    if path.exists() && path.is_dir() {
        fs::remove_dir_all(path)
            .map_err(|err| RustSourceProviderError::Copy(format!("remove {}: {err}", path.display())))?;
    } else if path.exists() {
        fs::remove_file(path)
            .map_err(|err| RustSourceProviderError::Copy(format!("remove {}: {err}", path.display())))?;
    }
    fs::create_dir_all(path).map_err(|err| RustSourceProviderError::Copy(format!("create {}: {err}", path.display())))
}

fn copy_provider_prefix(src: &Path, dst: &Path) -> Result<(), RustSourceProviderError> {
    let mut copied_entries = 0usize;
    copy_directory_contents(src, dst, &mut copied_entries)?;
    if copied_entries == 0 {
        return Err(RustSourceProviderError::Copy(format!("provider prefix {} was empty", src.display())));
    }
    Ok(())
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), RustSourceProviderError> {
    use std::os::unix::fs::PermissionsExt;

    const EXECUTABLE_FILE_MODE: u32 = 0o755;
    let mut permissions = fs::metadata(path)
        .map_err(|err| RustSourceProviderError::Read(format!("metadata {}: {err}", path.display())))?
        .permissions();
    permissions.set_mode(EXECUTABLE_FILE_MODE);
    fs::set_permissions(path, permissions)
        .map_err(|err| RustSourceProviderError::Read(format!("chmod {}: {err}", path.display())))
}

#[cfg(not(unix))]
fn make_executable(path: &Path) -> Result<(), RustSourceProviderError> {
    if path.is_file() {
        return Ok(());
    }
    Err(RustSourceProviderError::Read(format!("first stage script {} is missing", path.display())))
}

fn plan_smoke(
    provider_dir: &Path,
    scratch_dir: &Path,
    metadata: &RustSourceProviderMetadata,
) -> Result<RustSourceProviderSmokePlan, RustSourceProviderError> {
    if provider_dir.as_os_str().is_empty() {
        return Err(RustSourceProviderError::Smoke("provider dir is empty".to_string()));
    }
    if scratch_dir.as_os_str().is_empty() {
        return Err(RustSourceProviderError::Smoke("smoke scratch dir is empty".to_string()));
    }
    if metadata.host_triple.trim().is_empty() {
        return Err(RustSourceProviderError::Smoke("provider host triple is empty".to_string()));
    }
    debug_assert!(!provider_dir.as_os_str().is_empty());
    debug_assert!(!metadata.host_triple.trim().is_empty());
    let rustc_path = provider_dir.join("bin/rustc");
    Ok(RustSourceProviderSmokePlan {
        provider_dir: provider_dir.to_path_buf(),
        scratch_dir: scratch_dir.to_path_buf(),
        rustc_path,
        source_path: scratch_dir.join(SMOKE_SOURCE_FILE),
        output_path: scratch_dir.join(SMOKE_OUTPUT_FILE),
        target_triple: metadata.host_triple.clone(),
    })
}

fn smoke_source_text() -> String {
    format!(
        "#![no_std]\n#[no_mangle]\npub extern \"C\" fn mantle_rust_provider_smoke() -> u32 {{ {SMOKE_RETURN_CODE} }}\n"
    )
}

fn smoke_rustc_args(plan: &RustSourceProviderSmokePlan) -> Vec<OsString> {
    let args = vec![
        OsString::from("--target"),
        OsString::from(&plan.target_triple),
        OsString::from("--crate-name"),
        OsString::from(SMOKE_CRATE_NAME),
        OsString::from("--crate-type"),
        OsString::from("lib"),
        OsString::from("--emit"),
        OsString::from("link"),
        plan.source_path.clone().into_os_string(),
        OsString::from("-o"),
        plan.output_path.clone().into_os_string(),
    ];
    debug_assert!(args.iter().any(|arg| arg == "--target"));
    debug_assert!(!args.iter().any(|arg| arg == "--sysroot"));
    args
}

fn bounded_output_text(bytes: &[u8]) -> String {
    if bytes.len() <= SMOKE_OUTPUT_CAPTURE_BYTES {
        return String::from_utf8_lossy(bytes).to_string();
    }
    let mut text = String::from_utf8_lossy(&bytes[..SMOKE_OUTPUT_CAPTURE_BYTES]).to_string();
    text.push_str("\n<truncated>");
    text
}

fn copy_provider_tree(import_dir: &Path, output_dir: &Path) -> Result<(), RustSourceProviderError> {
    let parent = output_dir
        .parent()
        .ok_or_else(|| RustSourceProviderError::Copy(format!("{} has no parent", output_dir.display())))?;
    fs::create_dir_all(parent)
        .map_err(|err| RustSourceProviderError::Copy(format!("create {}: {err}", parent.display())))?;
    fs::create_dir(output_dir)
        .map_err(|err| RustSourceProviderError::Copy(format!("create {}: {err}", output_dir.display())))?;
    let mut copied_entries = 0usize;
    if let Err(err) = copy_directory_contents(import_dir, output_dir, &mut copied_entries) {
        cleanup_failed_output(output_dir);
        return Err(err);
    }
    Ok(())
}

fn copy_directory_contents(src: &Path, dst: &Path, copied_entries: &mut usize) -> Result<(), RustSourceProviderError> {
    debug_assert!(*copied_entries <= DIRECTORY_DIGEST_MAX_ENTRIES);
    debug_assert_ne!(src, dst);
    let mut pending_directories = Vec::with_capacity(1);
    pending_directories.push((src.to_path_buf(), dst.to_path_buf()));
    while let Some((source_dir, dest_dir)) = pending_directories.pop() {
        let entries = fs::read_dir(&source_dir)
            .map_err(|err| RustSourceProviderError::Copy(format!("read dir {}: {err}", source_dir.display())))?;
        for entry in entries {
            *copied_entries = copied_entries
                .checked_add(1)
                .ok_or_else(|| RustSourceProviderError::Copy("provider import entry count overflowed".to_string()))?;
            if *copied_entries > DIRECTORY_DIGEST_MAX_ENTRIES {
                return Err(RustSourceProviderError::Copy(format!(
                    "provider import has more than {DIRECTORY_DIGEST_MAX_ENTRIES} entries"
                )));
            }
            let entry = entry.map_err(|err| RustSourceProviderError::Copy(format!("read dir entry: {err}")))?;
            let source_path = entry.path();
            let dest_path = dest_dir.join(entry.file_name());
            let file_type = entry
                .file_type()
                .map_err(|err| RustSourceProviderError::Copy(format!("file type {}: {err}", source_path.display())))?;
            if file_type.is_dir() {
                fs::create_dir(&dest_path)
                    .map_err(|err| RustSourceProviderError::Copy(format!("create {}: {err}", dest_path.display())))?;
                pending_directories.push((source_path, dest_path));
            } else if file_type.is_file() {
                fs::copy(&source_path, &dest_path).map_err(|err| {
                    RustSourceProviderError::Copy(format!(
                        "copy {} -> {}: {err}",
                        source_path.display(),
                        dest_path.display()
                    ))
                })?;
            } else if file_type.is_symlink() {
                copy_symlink(&source_path, &dest_path)?;
            } else {
                return Err(RustSourceProviderError::Copy(format!(
                    "unsupported file type at {}",
                    source_path.display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(source_path: &Path, dest_path: &Path) -> Result<(), RustSourceProviderError> {
    let target = fs::read_link(source_path)
        .map_err(|err| RustSourceProviderError::Copy(format!("readlink {}: {err}", source_path.display())))?;
    std::os::unix::fs::symlink(&target, dest_path).map_err(|err| {
        RustSourceProviderError::Copy(format!("symlink {} -> {}: {err}", dest_path.display(), target.display()))
    })
}

#[cfg(not(unix))]
fn copy_symlink(source_path: &Path, _dest_path: &Path) -> Result<(), RustSourceProviderError> {
    Err(RustSourceProviderError::Copy(format!(
        "symlink import is unsupported on this platform at {}",
        source_path.display()
    )))
}

fn remove_import_output(output_dir: &Path) -> Result<(), RustSourceProviderError> {
    if !output_dir.exists() {
        return Ok(());
    }
    fs::remove_dir_all(output_dir)
        .map_err(|err| RustSourceProviderError::Copy(format!("remove {}: {err}", output_dir.display())))
}

fn cleanup_failed_output(output_dir: &Path) {
    if let Err(cleanup_error) = remove_import_output(output_dir) {
        eprintln!("warning: failed to clean Rust source provider output: {cleanup_error}");
    }
}

fn observed_provider_artifacts(
    provider_dir: &Path,
    metadata: &RustSourceProviderMetadata,
) -> Result<Vec<RustProviderObservedArtifact>, RustSourceProviderError> {
    let mut observed = Vec::with_capacity(metadata.artifacts.len());
    for artifact in &metadata.artifacts {
        let path = provider_dir.join(&artifact.path);
        if !path.exists() {
            return Err(RustSourceProviderError::MissingArtifact(format!("{} at {}", artifact.path, path.display())));
        }
        observed.push(RustProviderObservedArtifact {
            role: artifact.role,
            path: artifact.path.clone(),
            content_digest_blake3: observed_provider_artifact_digest(artifact.role, &path)?,
        });
    }
    Ok(observed)
}

pub(crate) fn observed_provider_receipts(
    provider_dir: &Path,
    metadata: &RustSourceProviderMetadata,
) -> Result<Vec<RustProviderObservedBuildReceipt>, RustSourceProviderError> {
    let mut observed = Vec::with_capacity(metadata.build_receipts.len());
    for receipt in &metadata.build_receipts {
        let path = provider_dir.join(&receipt.path);
        let bytes = fs::read(&path)
            .map_err(|err| RustSourceProviderError::Read(format!("provider receipt {}: {err}", path.display())))?;
        if bytes.is_empty() {
            return Err(RustSourceProviderError::Read(format!("provider receipt {} is empty", path.display())));
        }
        let parsed = serde_json::from_slice::<RustSourceProviderBuildReceipt>(&bytes)
            .map_err(|err| RustSourceProviderError::Parse(format!("provider receipt {}: {err}", path.display())))?;
        observed.push(RustProviderObservedBuildReceipt {
            path: receipt.path.clone(),
            content_digest_blake3: blake3::hash(&bytes).to_hex().to_string(),
            receipt: parsed,
        });
    }
    Ok(observed)
}

fn observed_provider_artifact_digest(role: RustProviderRole, path: &Path) -> Result<String, RustSourceProviderError> {
    if path.is_file() {
        let bytes =
            fs::read(path).map_err(|err| RustSourceProviderError::Digest(format!("read {}: {err}", path.display())))?;
        validate_observed_provider_artifact_bytes(role, path, &bytes)?;
        return Ok(blake3::hash(&bytes).to_hex().to_string());
    }
    if path.is_dir() {
        return directory_digest_blake3(path);
    }
    Err(RustSourceProviderError::MissingArtifact(format!(
        "{} is neither file nor directory",
        path.display()
    )))
}

fn validate_observed_provider_artifact_bytes(
    role: RustProviderRole,
    path: &Path,
    bytes: &[u8],
) -> Result<(), RustSourceProviderError> {
    if !matches!(role, RustProviderRole::Rustc | RustProviderRole::Cargo) {
        return Ok(());
    }
    if !looks_like_text_artifact(bytes) {
        return Ok(());
    }
    let scan_len = bytes.len().min(RUST_PROVIDER_ARTIFACT_MARKER_SCAN_BYTES);
    let text = String::from_utf8_lossy(&bytes[..scan_len]);
    if let Some(marker) = crate::source_toolchain_closure::disallowed_rust_provider_marker(&text) {
        return Err(RustSourceProviderError::Validate(format!(
            "provider artifact {} contains disallowed Rust provider marker '{marker}'",
            path.display()
        )));
    }
    Ok(())
}

fn looks_like_text_artifact(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"#!") {
        return true;
    }
    let probe_len = bytes.len().min(RUST_PROVIDER_ARTIFACT_TEXT_PROBE_BYTES);
    let probe = &bytes[..probe_len];
    !probe.contains(&0) && std::str::from_utf8(probe).is_ok()
}

fn content_digest_blake3(path: &Path) -> Result<String, RustSourceProviderError> {
    if path.is_file() {
        return file_digest_blake3(path);
    }
    if path.is_dir() {
        return directory_digest_blake3(path);
    }
    Err(RustSourceProviderError::MissingArtifact(format!(
        "{} is neither file nor directory",
        path.display()
    )))
}

fn file_digest_blake3(path: &Path) -> Result<String, RustSourceProviderError> {
    Ok(file_blake3_hash(path)?.to_hex().to_string())
}

fn file_blake3_hash(path: &Path) -> Result<blake3::Hash, RustSourceProviderError> {
    rust_capability(BootstrapEffect::ReadInput, || {
        File::open(path)
            .and_then(|file| {
                let mut hasher = blake3::Hasher::new();
                hasher.update_reader(file)?;
                Ok(hasher.finalize())
            })
            .map_err(|err| RustSourceProviderError::Digest(format!("read {}: {err}", path.display())))
    })
}

fn directory_digest_blake3(dir: &Path) -> Result<String, RustSourceProviderError> {
    rust_capability(BootstrapEffect::ReadInput, || {
        debug_assert!(dir.is_dir());
        let mut entries = Vec::with_capacity(1);
        collect_relative_paths(dir, dir, &mut entries)?;
        debug_assert!(entries.len() <= DIRECTORY_DIGEST_MAX_ENTRIES);
        if entries.len() > DIRECTORY_DIGEST_MAX_ENTRIES {
            return Err(RustSourceProviderError::Digest(format!(
                "directory {} has more than {DIRECTORY_DIGEST_MAX_ENTRIES} entries",
                dir.display()
            )));
        }
        entries.sort();
        let mut hasher = blake3::Hasher::new();
        for relative in &entries {
            let full = dir.join(relative);
            hasher.update(relative.as_bytes());
            hasher.update(b"\0");
            if full.is_dir() {
                hasher.update(b"dir");
            } else if full.is_file() {
                hasher.update(b"file");
                let file = File::open(&full)
                    .map_err(|err| RustSourceProviderError::Digest(format!("read {}: {err}", full.display())))?;
                hasher
                    .update_reader(file)
                    .map_err(|err| RustSourceProviderError::Digest(format!("read {}: {err}", full.display())))?;
            } else if full.is_symlink() {
                hasher.update(b"symlink");
                let target = fs::read_link(&full)
                    .map_err(|err| RustSourceProviderError::Digest(format!("readlink {}: {err}", full.display())))?;
                hasher.update(target.to_string_lossy().as_bytes());
            }
        }
        Ok(hasher.finalize().to_hex().to_string())
    })
}

fn collect_relative_paths(root: &Path, current: &Path, out: &mut Vec<String>) -> Result<(), RustSourceProviderError> {
    debug_assert!(current.starts_with(root));
    debug_assert!(out.len() <= DIRECTORY_DIGEST_MAX_ENTRIES);
    let mut pending_directories = Vec::with_capacity(1);
    pending_directories.push(current.to_path_buf());
    while let Some(directory) = pending_directories.pop() {
        let entries = fs::read_dir(&directory)
            .map_err(|err| RustSourceProviderError::Digest(format!("read dir {}: {err}", directory.display())))?;
        for entry in entries {
            if out.len() >= DIRECTORY_DIGEST_MAX_ENTRIES {
                return Err(RustSourceProviderError::Digest(format!(
                    "directory {} has more than {DIRECTORY_DIGEST_MAX_ENTRIES} entries",
                    root.display()
                )));
            }
            let entry = entry.map_err(|err| RustSourceProviderError::Digest(format!("read dir entry: {err}")))?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .map_err(|err| RustSourceProviderError::Digest(format!("strip prefix: {err}")))?
                .to_string_lossy()
                .to_string();
            out.push(relative);
            if path.is_dir() && !path.is_symlink() {
                pending_directories.push(path);
            }
        }
    }
    Ok(())
}
