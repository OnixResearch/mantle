#![forbid(unsafe_code)]

use super::*;
use crate::source_toolchain_closure::RUST_SOURCE_PROVIDER_ID;
use crate::source_toolchain_closure::RUST_SOURCE_PROVIDER_RECEIPT_SCHEMA;
use crate::source_toolchain_closure::RUST_SOURCE_PROVIDER_SCHEMA;
use crate::source_toolchain_closure::RustProviderArtifact;
use crate::source_toolchain_closure::RustProviderBuildReceiptIdentity;
use crate::source_toolchain_closure::RustProviderReceiptArtifact;
use crate::source_toolchain_closure::RustProviderReceiptStep;
use crate::source_toolchain_closure::RustProviderRole;
use crate::source_toolchain_closure::RustProviderSourceIdentity;
use crate::source_toolchain_closure::RustSourceProviderBuildReceipt;
use crate::source_toolchain_closure::RustSourceProviderProvenance;
use crate::source_toolchain_closure::ToolchainBuildReceiptKind;
use crate::source_toolchain_closure::ToolchainSourceKind;

const HOST_TRIPLE: &str = "x86_64-unknown-linux-gnu";
const TARGET_TRIPLE: &str = "x86_64-unknown-linux-musl";
const SYNTHETIC_RLIB_BYTES: &[u8] = b"synthetic rlib\n";
const SYNTHETIC_RUSTC_UNEXPECTED_SYSROOT_EXIT_CODE: u32 = 3;
const FIRST_STAGE_TEST_SOURCE_COUNT: usize = 2;
const STAGE_CONSTRUCTION_IDENTITY_ARGUMENT_COUNT: usize = 3;
const FULL_SOURCE_STAGE_CONSTRUCTION_IDENTITY_ARGUMENT_COUNT: usize = 10;
const FULL_SOURCE_TEST_CLOSURE_RECORD_COUNT: u32 = 7;
const RUSTC_STAGE1_TEST_SOURCE_COUNT: usize = 1;
const RUSTC_STAGE1_BOOTSTRAP_PROVIDER_SOURCE_COUNT: usize = 1;
const RUSTC_FINAL_TEST_SOURCE_COUNT: usize = 1;
const RUSTC_STAGE1_NEXT_ID: &str = "rust-1.92.0-stage1";
const RUSTC_STAGE1_FINAL_CHAIN_ID: &str = "rust-1.93.1-stage1";
const RUSTC_FINAL_STAGE_ID: &str = "rust-1.94.0-final";
const SOURCE_ARCHIVE_FILE_MODE: u32 = 0o644;
const SOURCE_ARCHIVE_EXECUTABLE_FILE_MODE: u32 = 0o755;
const OBSERVED_RUST_190_SOURCE_TREE_ENTRIES: usize = 279_266;
const _: () = assert!(DIRECTORY_DIGEST_MAX_ENTRIES > OBSERVED_RUST_190_SOURCE_TREE_ENTRIES);
const _: () = assert!(OBSERVED_RUST_190_SOURCE_TREE_ENTRIES > 0);
const SHA256_HEX_CHAR_COUNT: usize = 64;
const FIRST_STAGE_PATCH_PLAN_MIN_OPERATIONS: usize = 9;
const RUST_BOOTSTRAP_PATCH_PLAN_MIN_OPERATIONS: usize = 6;
#[cfg(unix)]
const EXECUTABLE_MODE: u32 = 0o755;

#[cfg(unix)]
#[test]
fn generated_stage_rejects_script_changed_after_producer_render_before_launch() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("stage.sh");
    let log = temp.path().join("stage.log");
    let marker = temp.path().join("unexpected-execution");
    let producer_bytes = b"#!/bin/sh\nexit 0\n";
    fs::write(&script, producer_bytes).unwrap();
    fs::write(&script, format!("#!/bin/sh\nprintf launched > {}\n", shell_quote(&marker.display().to_string())))
        .unwrap();
    super::make_executable(&script).unwrap();

    let expected_digest = blake3::hash(producer_bytes);
    let error = run_generated_script_with_log(&script, &log, None, &expected_digest).unwrap_err();
    assert!(error.to_string().contains("differs from producer-rendered bytes"));
    assert!(!log.exists());
    assert!(!marker.exists());
}

#[cfg(unix)]
#[test]
fn generated_stage_launches_unchanged_producer_rendered_script() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("stage.sh");
    let log = temp.path().join("stage.log");
    let marker = temp.path().join("expected-execution");
    let producer_bytes = format!("#!/bin/sh\nprintf launched > {}\n", shell_quote(&marker.display().to_string()));
    let expected_digest = blake3::hash(producer_bytes.as_bytes());
    fs::write(&script, producer_bytes).unwrap();
    super::make_executable(&script).unwrap();

    let status = run_generated_script_with_log(&script, &log, None, &expected_digest).unwrap();
    assert!(status.success());
    assert_eq!(fs::read(marker).unwrap(), b"launched");
    assert!(log.is_file());
}

#[test]
fn generated_script_command_uses_selected_interpreter_without_ambient_fallback() {
    let script = Path::new("/proof/attempt/with/a/long/path/generated-stage.sh");
    let interpreter = Path::new("/verified/host-tools/busybox/bin/sh");

    let direct = generated_script_command(script, None);
    let interpreted = generated_script_command(script, Some(interpreter));

    assert_eq!(direct.get_program(), script.as_os_str());
    assert_eq!(direct.get_args().count(), 0);
    assert_eq!(interpreted.get_program(), interpreter.as_os_str());
    assert_eq!(interpreted.get_args().collect::<Vec<_>>(), vec![script.as_os_str()]);
}

#[cfg(unix)]
#[test]
fn generated_script_launch_retry_is_bounded_and_etxtbsy_only() {
    let transient = std::io::Error::from_raw_os_error(libc::ETXTBSY);
    let permanent = std::io::Error::from_raw_os_error(libc::EACCES);

    assert!(should_retry_generated_script_launch(&transient, 1));
    assert!(!should_retry_generated_script_launch(&transient, GENERATED_SCRIPT_LAUNCH_MAX_ATTEMPTS));
    assert!(!should_retry_generated_script_launch(&permanent, 1));
}

#[cfg(unix)]
#[test]
fn smoke_process_retry_is_bounded_and_text_file_busy_only() {
    use std::os::unix::process::ExitStatusExt;

    let transient = Output {
        status: ExitStatus::from_raw(SHELL_COMMAND_NOT_EXECUTABLE_EXIT_CODE << UNIX_EXIT_STATUS_SHIFT_BITS),
        stdout: Vec::new(),
        stderr: TEXT_FILE_BUSY_MESSAGE.as_bytes().to_vec(),
    };
    let wrong_status = Output {
        status: ExitStatus::from_raw(1 << UNIX_EXIT_STATUS_SHIFT_BITS),
        stdout: Vec::new(),
        stderr: TEXT_FILE_BUSY_MESSAGE.as_bytes().to_vec(),
    };
    let wrong_message = Output {
        status: ExitStatus::from_raw(SHELL_COMMAND_NOT_EXECUTABLE_EXIT_CODE << UNIX_EXIT_STATUS_SHIFT_BITS),
        stdout: Vec::new(),
        stderr: b"permission denied".to_vec(),
    };

    assert!(should_retry_smoke_process_output(&transient, 1));
    assert!(!should_retry_smoke_process_output(&transient, GENERATED_SCRIPT_LAUNCH_MAX_ATTEMPTS));
    assert!(!should_retry_smoke_process_output(&wrong_status, 1));
    assert!(!should_retry_smoke_process_output(&wrong_message, 1));
}

#[test]
fn checked_in_source_recipe_selects_command_materializer_without_prebuilt_route() {
    let recipe = include_str!("../../bootstrap/rust-source.ncl");

    assert!(recipe.contains("mantle-rust-source-provider-materialization-recipe-v1"));
    assert!(recipe.contains("mantle bootstrap rust-source-provider"));
    assert!(recipe.contains("bootstrap/rust-source-musl-host-plan.ncl"));
    assert!(!recipe.contains("rust-source-provider-blocked"));
    assert!(!recipe.contains("materialization is not implemented"));
    assert!(!recipe.contains("import \"rust.ncl\""));
}

#[test]
fn downstream_native_consumers_do_not_branch_on_rust_bootstrap_internals() {
    let downstream_sources = [
        ("rust_plan", include_str!("../rust_plan.rs")),
        ("native_toolchain_closure", include_str!("../native_toolchain_closure.rs")),
        ("cargo_free_self_build", include_str!("../cargo_free_self_build.rs")),
    ];
    let internal_markers = ["mrustc", "minicargo", "run_rustc"];

    for (source_name, source_text) in downstream_sources {
        for marker in internal_markers {
            assert!(
                !source_text.contains(marker),
                "{source_name} must consume provider metadata/capabilities, not compiler-bootstrap detail {marker}"
            );
        }
    }
}

fn assert_patch_plan_operation(
    manifest: &serde_json::Value,
    stage_id: &str,
    operation_id: &str,
    min_operation_count: usize,
) {
    assert_eq!(manifest["patch_plan"]["schema"], crate::rust_bootstrap_patch_plan::RUST_BOOTSTRAP_PATCH_PLAN_SCHEMA);
    assert_eq!(manifest["patch_plan"]["input"]["stage_id"], stage_id);
    assert_eq!(manifest["patch_plan"]["input_digest_blake3"].as_str().unwrap().len(), SHA256_HEX_CHAR_COUNT);
    assert_eq!(manifest["patch_plan"]["output_digest_blake3"].as_str().unwrap().len(), SHA256_HEX_CHAR_COUNT);
    let operations = manifest["patch_plan"]["operations"].as_array().unwrap();
    assert!(operations.len() >= min_operation_count);
    assert!(operations.iter().any(|operation| operation["id"] == operation_id));
}

fn assert_receipt_has_patch_plan_step(receipt_path: &Path, operation_id: &str) {
    let receipt: serde_json::Value = serde_json::from_slice(&fs::read(receipt_path).unwrap()).unwrap();
    let steps = receipt["build_steps"].as_array().unwrap();
    let patch_step = steps.iter().find(|step| step["name"] == "record-rust-bootstrap-patch-plan").unwrap();
    let arguments = patch_step["arguments"].as_array().unwrap();
    assert!(arguments.iter().any(|argument| argument.as_str().unwrap().contains("output-digest=")));
    assert!(arguments.iter().any(|argument| argument.as_str().unwrap().contains(operation_id)));
    assert_eq!(patch_step["program"], "mantle-rust-bootstrap-patch-plan");
}

fn assert_stage_construction_evidence(provider_dir: &Path, stage_id: &str) {
    let stage_dir = provider_dir.join(STAGE_CONSTRUCTION_EVIDENCE_RELATIVE_DIR).join(stage_id);
    let expected_files = [
        STAGE_EVIDENCE_PLAN_FILE,
        STAGE_EVIDENCE_SCRIPT_FILE,
        STAGE_EVIDENCE_BUILD_FILE,
        STAGE_EVIDENCE_RECEIPT_FILE,
        STAGE_EVIDENCE_METADATA_FILE,
        STAGE_EVIDENCE_SMOKE_FILE,
    ];
    assert_eq!(expected_files.len(), STAGE_CONSTRUCTION_EVIDENCE_FILE_COUNT);
    assert!(stage_dir.is_dir());
    for file_name in expected_files {
        assert!(stage_dir.join(file_name).is_file(), "missing {file_name} for stage {stage_id}");
    }
}

fn assert_receipt_has_stage_construction_identity(receipt_path: &Path) {
    let receipt: serde_json::Value = serde_json::from_slice(&fs::read(receipt_path).unwrap()).unwrap();
    let steps = receipt["build_steps"].as_array().unwrap();
    let identity_steps: Vec<&serde_json::Value> =
        steps.iter().filter(|step| step["name"] == "record-stage-construction-identity").collect();
    assert_eq!(identity_steps.len(), 1);
    let identity_step = identity_steps[0];
    let arguments = identity_step["arguments"].as_array().unwrap();
    assert_eq!(arguments.len(), STAGE_CONSTRUCTION_IDENTITY_ARGUMENT_COUNT);
    assert_eq!(identity_step["program"], "mantle-provider-digest");
    assert!(arguments.iter().any(|argument| {
        argument.as_str().is_some_and(|value| {
            value.strip_prefix("stage-plan-blake3=").is_some_and(|digest| digest.len() == SHA256_HEX_CHAR_COUNT)
        })
    }));
    assert!(arguments.iter().any(|argument| {
        argument.as_str().is_some_and(|value| {
            value.strip_prefix("script-blake3=").is_some_and(|digest| digest.len() == SHA256_HEX_CHAR_COUNT)
        })
    }));
}

fn unsupported_patch_operation(phase: RustBootstrapPatchPhase) -> RustBootstrapPatchOperation {
    RustBootstrapPatchOperation {
        id: "unsupported-test-operation".to_string(),
        kind: RustBootstrapPatchOperationKind::Unsupported,
        phase,
        summary: "exercise fail-closed shell operation dispatch".to_string(),
        source_id: None,
        expected_anchor: Some("synthetic anchor".to_string()),
    }
}

#[test]
fn stage_construction_evidence_rejects_missing_source_file() {
    let temp = tempfile::tempdir().unwrap();
    let evidence_root = temp.path().join("evidence");
    let missing = temp.path().join("missing");
    fs::create_dir(&evidence_root).unwrap();

    let error = persist_stage_construction_evidence_source(&evidence_root, RustStageConstructionEvidenceSource {
        stage_id: "missing-stage",
        plan_path: &missing,
        script_path: &missing,
        build_manifest_path: &missing,
        receipt_path: missing.clone(),
        metadata_path: &missing,
        smoke_summary_path: missing.clone(),
    })
    .unwrap_err();

    assert!(matches!(error, RustSourceProviderError::Copy(_)));
    assert!(error.to_string().contains("stage construction evidence source"));
}

#[test]
fn first_stage_patch_operation_dispatch_rejects_unsupported_operation() {
    let mut script = String::new();
    let operation = unsupported_patch_operation(RustBootstrapPatchPhase::BeforeFirstStageMainMake);

    let err = push_first_stage_patch_plan_operation(&mut script, &operation, false).unwrap_err();

    assert!(script.is_empty());
    assert!(err.to_string().contains("unsupported first-stage script patch operation"));
}

#[test]
fn rust_bootstrap_patch_operation_dispatch_rejects_unsupported_operation() {
    let mut script = String::new();
    let operation = unsupported_patch_operation(RustBootstrapPatchPhase::RustBootstrapBeforeXpy);

    let err = push_rustc_source_patch_plan_operation(&mut script, &operation).unwrap_err();

    assert!(script.is_empty());
    assert!(err.to_string().contains("unsupported Rust bootstrap script patch operation"));
}

#[test]
fn musl_target_tool_candidates_include_source_root_aliases_only() {
    let candidates = musl_target_tool_program_candidates("gcc");
    let words = musl_target_tool_program_candidates_shell_words("gcc");
    let machine_aliases = musl_target_machine_aliases_shell_words();

    assert_eq!(candidates[0], "x86_64-unknown-linux-musl-gcc");
    assert!(candidates.iter().any(|candidate| candidate == "x86_64-linux-musl-gcc"));
    assert!(words.contains("x86_64-unknown-linux-musl-gcc"));
    assert!(words.contains("x86_64-linux-musl-gcc"));
    assert!(machine_aliases.contains("x86_64-unknown-linux-musl"));
    assert!(machine_aliases.contains("x86_64-linux-musl"));
    assert!(!candidates.iter().any(|candidate| candidate == "cc"));
    assert!(!words.contains(" ld "));
}

#[test]
fn full_source_llvm_config_binds_only_receipt_bound_linux_headers() {
    let context = full_source_execution_context_fixture();
    let mut full_source_config = String::new();
    let mut compatibility_config = String::new();

    push_rustc_source_llvm_config(&mut full_source_config, Some(&context));
    push_rustc_source_llvm_config(&mut compatibility_config, None);

    assert!(full_source_config.contains("cflags = \"$MANTLE_LINUX_HEADERS_CFLAGS\""));
    assert!(full_source_config.contains("cxxflags = \"$MANTLE_LINUX_HEADERS_CFLAGS\""));
    assert!(!full_source_config.contains("/usr/include"));
    assert!(!compatibility_config.contains("MANTLE_LINUX_HEADERS_CFLAGS"));
}

#[test]
fn full_source_tool_bindings_reject_missing_perl_without_ambient_fallback() {
    let mut context = full_source_execution_context_fixture();
    context.host_tools.manifest.tools.retain(|tool| tool.role != FullSourceRustHostToolRole::Perl);
    let mut script = String::new();

    let error = push_full_source_tool_bindings(&mut script, &context).unwrap_err();

    assert!(script.is_empty());
    assert!(error.to_string().contains("host-tool role Perl is missing"));
}

#[test]
fn full_source_first_stage_script_omits_compatibility_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output = dir.path().join("provider-out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "source-built recipe\n").unwrap();
    write_test_route_plan(dir.path());
    let recipe_digest = blake3::hash(b"source-built recipe\n").to_hex().to_string();
    let mut plan = plan_materialization(&recipe, None, &output, &scratch, &recipe_digest).unwrap();
    plan.full_source_context = Some(full_source_execution_context_fixture());
    let route = load_rust_source_provider_route(&plan.route_plan_path).unwrap();
    let boundary = prepare_first_stage_boundary(&plan, &route).unwrap();

    let script = first_stage_boundary_script(&boundary).unwrap();
    let manifest: serde_json::Value =
        serde_json::from_slice(&first_stage_boundary_manifest(&boundary).unwrap()).unwrap();

    assert_eq!(manifest["full_source_execution"]["host_support_inputs"][0]["id"], "linux-headers");
    assert_eq!(
        manifest["full_source_execution"]["host_support_inputs"][0]["content_digest_blake3"],
        "1".repeat(SHA256_HEX_CHAR_COUNT)
    );
    assert!(script.starts_with("#!/receipt-bound/sh\n"));
    assert!(script.contains("ambient discovery disabled"));
    assert!(script.contains("MANTLE_ZLIB_ARCHIVE='/lib/libz.a'"));
    assert!(script.contains("MANTLE_LINUX_HEADERS_ROOT='/receipt-bound/linux-headers'"));
    assert!(script.contains("export CXXFLAGS=\"$MRUSTC_CXXFLAGS $ZLIB_CFLAGS $MANTLE_LINUX_HEADERS_CFLAGS\""));
    assert!(script.contains("target_toolchain_root=\"$MANTLE_TARGET_TOOLCHAIN_ROOT\""));
    assert!(script.contains("authenticated-mrustc-0.12.0"));
    assert!(script.contains("authenticated Rust source rewrite mrustc-ivar-bounds"));
    assert!(script.contains("context.possible_ivar_vals.resize(te->index + 1);"));
    assert!(script.contains("mrustc_patch_skipped"));
    assert!(script.contains("authenticated Rust source rewrite rustc-errors-presult"));
    assert!(script.contains("authenticated Rust source rewrite rustc-middle-tys-inputs"));
    assert!(!script.contains("ZLIB_CFLAGS=\nZLIB_LIBS=\n"));
    assert!(!script.contains("git show"));
    assert!(!script.contains("git diff-index"));
    assert!(!script.contains("command -v"));
    assert!(!script.contains("/nix/store"));
}

fn full_source_execution_context_fixture() -> FullSourceRustExecutionContext {
    use crate::full_source_rust_binding::FULL_SOURCE_RUST_HOST_TOOL_SCHEMA;
    use crate::full_source_rust_binding::FullSourceNativeProviderAdmissionIdentity;
    use crate::full_source_rust_binding::FullSourceRustHostSupportInputBinding;
    use crate::full_source_rust_binding::FullSourceRustHostToolBinding;
    use crate::full_source_rust_binding::FullSourceRustHostToolManifest;
    use crate::full_source_rust_binding::FullSourceRustHostToolRole;
    use crate::full_source_rust_binding_shell::FullSourceRustHostToolObservation;

    let tool = |role, name: &str| FullSourceRustHostToolBinding {
        role,
        path: format!("/receipt-bound/{name}"),
        content_digest_blake3: "a".repeat(SHA256_HEX_CHAR_COUNT),
        source_id: format!("{name}-source"),
        construction_receipt_path: format!("/receipt-bound/{name}.receipt.json"),
        construction_receipt_digest_blake3: "b".repeat(SHA256_HEX_CHAR_COUNT),
    };
    FullSourceRustExecutionContext {
        native_provider_dir: PathBuf::from("/native-provider"),
        rust_source_archive_dir: PathBuf::from("/receipt-bound/sources"),
        linux_headers_root: PathBuf::from("/receipt-bound/linux-headers"),
        admission: FullSourceNativeProviderAdmissionIdentity {
            schema: "mantle-full-source-provider-admission-v2".to_string(),
            status: "admitted".to_string(),
            provider_id: "full-source-v1".to_string(),
            provider_target: "x86_64-linux-musl".to_string(),
            compiler_target: "x86_64-unknown-linux-musl".to_string(),
            admission_report_digest_blake3: "d".repeat(SHA256_HEX_CHAR_COUNT),
            metadata_digest_blake3: "e".repeat(SHA256_HEX_CHAR_COUNT),
            output_digest_blake3: "f".repeat(SHA256_HEX_CHAR_COUNT),
            expected_output_digest_blake3: "f".repeat(SHA256_HEX_CHAR_COUNT),
            source_closure_manifest_blake3: "0".repeat(SHA256_HEX_CHAR_COUNT),
            expected_source_closure_manifest_blake3: "0".repeat(SHA256_HEX_CHAR_COUNT),
            source_closure_record_count: FULL_SOURCE_TEST_CLOSURE_RECORD_COUNT,
        },
        host_tools: FullSourceRustHostToolObservation {
            manifest: FullSourceRustHostToolManifest {
                schema: FULL_SOURCE_RUST_HOST_TOOL_SCHEMA.to_string(),
                source_policy: "authenticated-offline-only".to_string(),
                ambient_tool_discovery: false,
                tools: vec![
                    tool(FullSourceRustHostToolRole::Make, "make"),
                    tool(FullSourceRustHostToolRole::Cmake, "cmake"),
                    tool(FullSourceRustHostToolRole::Python, "python"),
                    tool(FullSourceRustHostToolRole::Perl, "perl"),
                    tool(FullSourceRustHostToolRole::Busybox, "busybox"),
                ],
                support_inputs: vec![FullSourceRustHostSupportInputBinding {
                    id: "linux-headers".to_string(),
                    path: "/receipt-bound/linux-headers".to_string(),
                    content_digest_blake3: "1".repeat(SHA256_HEX_CHAR_COUNT),
                    source_id: "linux-6.6".to_string(),
                    attestation_path: "/receipt-bound/linux-headers-attestation.json".to_string(),
                    attestation_digest_blake3: "2".repeat(SHA256_HEX_CHAR_COUNT),
                }],
            },
            manifest_digest_blake3: "c".repeat(SHA256_HEX_CHAR_COUNT),
        },
    }
}

fn full_source_archive_fixture(id: &str) -> RustSourceProviderBootstrapSource {
    RustSourceProviderBootstrapSource {
        id: id.to_string(),
        kind: ToolchainSourceKind::Tarball,
        name: "offline-rust-source".to_string(),
        version: "1.0.0".to_string(),
        url: "https://127.0.0.1:9/network-must-not-be-used.tar.gz".to_string(),
        sha256_hex: "a".repeat(SHA256_HEX_CHAR_COUNT),
    }
}

#[test]
fn full_source_stage_identity_binds_native_closure_and_host_tools() {
    let context = full_source_execution_context_fixture();
    let step = stage_construction_identity_receipt_step(
        &"a".repeat(SHA256_HEX_CHAR_COUNT),
        &"b".repeat(SHA256_HEX_CHAR_COUNT),
        RUST_BOOTSTRAP_JOB_COUNT,
        Some(&context),
    )
    .expect("full-source context fixture must bind Linux headers");

    assert_eq!(step.name, "record-stage-construction-identity");
    assert_eq!(step.arguments.len(), FULL_SOURCE_STAGE_CONSTRUCTION_IDENTITY_ARGUMENT_COUNT);
    assert!(step.arguments.contains(&format!("native-provider-id={}", context.admission.provider_id)));
    assert!(
        step.arguments
            .contains(&format!("native-provider-output-blake3={}", context.admission.output_digest_blake3))
    );
    assert!(
        step.arguments
            .contains(&format!("source-closure-blake3={}", context.admission.source_closure_manifest_blake3))
    );
    assert!(
        step.arguments
            .contains(&format!("host-tool-manifest-blake3={}", context.host_tools.manifest_digest_blake3))
    );
    assert!(step.arguments.contains(&format!(
        "linux-headers-blake3={}",
        context.host_tools.manifest.support_inputs[0].content_digest_blake3
    )));
}

#[test]
fn full_source_archive_acquisition_reads_only_the_verified_local_path() {
    let dir = tempfile::tempdir().unwrap();
    let source = full_source_archive_fixture("rust-offline-positive");
    let archive_path = dir.path().join("rust-offline-positive.tar.gz");
    let expected = b"offline-rust-source";
    fs::write(&archive_path, expected).unwrap();
    let mut context = full_source_execution_context_fixture();
    context.rust_source_archive_dir = dir.path().to_path_buf();

    let observed = fetch_first_stage_source_bytes(&source, Some(&context)).unwrap();

    assert_eq!(observed.bytes, expected);
    assert_eq!(observed.source_policy, "authenticated-offline-only");
    assert_eq!(observed.source_input_path, Some(archive_path));
}

#[test]
fn full_source_archive_acquisition_rejects_a_missing_local_source() {
    let dir = tempfile::tempdir().unwrap();
    let source = full_source_archive_fixture("rust-offline-missing");
    let mut context = full_source_execution_context_fixture();
    context.rust_source_archive_dir = dir.path().to_path_buf();

    let error = fetch_first_stage_source_bytes(&source, Some(&context)).unwrap_err().to_string();

    assert!(error.contains("offline source 'rust-offline-missing'"));
    assert!(error.contains("rust-offline-missing.tar.gz"));
    assert!(!error.contains("127.0.0.1"));
}

#[test]
fn materializer_rejects_non_elf_host_tools_before_candidate_publication() {
    let _guard = crate::process_env::lock_process_env();
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output = dir.path().join("out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "source-built recipe\n").unwrap();
    write_test_route_plan(dir.path());
    let error = materialize_rust_source_provider(&recipe, &output, &scratch, false).unwrap_err();
    assert!(error.to_string().contains("not x86_64 little-endian ELF64"));
    assert!(!output.exists());
    assert!(!scratch.join(RUSTC_STAGE1_PROVIDER_CANDIDATE_DIR).exists());
    assert!(scratch.join(RUSTC_STAGE1_BUILD_MANIFEST_FILE).is_file());
}

#[test]
fn first_stage_cargo_all_static_patch_rejects_missing_makefile_line() {
    let _guard = crate::process_env::lock_process_env();
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output = dir.path().join("out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "source-built recipe\n").unwrap();
    let broken_run_rustc_makefile = std::str::from_utf8(test_mrustc_run_rustc_makefile())
        .unwrap()
        .replace(FIRST_STAGE_RUN_RUSTC_CARGO_BUILD_LINE, "\tprintf 'missing cargo build line\\n'");
    let sources =
        write_test_source_archives_with_mrustc_run_rustc_makefile(dir.path(), broken_run_rustc_makefile.as_bytes());
    write_test_route_plan_with_sources(dir.path(), &sources, &sources.mrustc_sha256_hex);
    rewrite_test_route_plan_to_musl_host(dir.path());

    let err = materialize_rust_source_provider(&recipe, &output, &scratch, false).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("first-stage mrustc/minicargo build failed"));
    let build_log = fs::read_to_string(scratch.join(FIRST_STAGE_BUILD_LOG_FILE)).unwrap();
    assert!(
        build_log.contains("mrustc run_rustc Makefile lacks expected Cargo build line for all-static normalization")
    );
    assert!(!output.join(RUST_SOURCE_PROVIDER_METADATA_PATH).exists());
}

#[test]
fn materializer_rejects_invalid_explicit_source_root_env_in_subprocess() {
    let invalid_root_parent = tempfile::tempdir().unwrap();
    let invalid_root = invalid_root_parent.path().join("missing-source-root");
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("rust_source_provider::tests::materializer_invalid_explicit_source_root_child")
        .arg("--exact")
        .arg("--nocapture")
        .env("MANTLE_TEST_INVALID_SOURCE_ROOT_CHILD", "1")
        .env(FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_VAR, &invalid_root)
        .env_remove(FIRST_STAGE_SOURCE_ROOT_VAR)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "child status: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn materializer_invalid_explicit_source_root_child() {
    let _guard = crate::process_env::lock_process_env();
    if std::env::var_os("MANTLE_TEST_INVALID_SOURCE_ROOT_CHILD").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output = dir.path().join("out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "source-built recipe\n").unwrap();
    write_test_musl_host_route_plan(dir.path());

    let err = materialize_rust_source_provider(&recipe, &output, &scratch, false).unwrap_err();

    let message = err.to_string();
    assert!(message.contains("first-stage mrustc/minicargo build failed"));
    let build_log = fs::read_to_string(scratch.join(FIRST_STAGE_BUILD_LOG_FILE)).unwrap();
    assert!(build_log.contains(FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_GCC_MISSING));
    assert!(!output.exists());
}

#[test]
fn materializer_uses_explicit_route_plan_when_default_plan_is_absent() {
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let explicit_plan = dir.path().join("custom-rust-source-plan.ncl");
    let output = dir.path().join("out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "source-built recipe\n").unwrap();
    write_test_route_plan(dir.path());
    fs::rename(dir.path().join(RUST_SOURCE_PROVIDER_PLAN_FILE), &explicit_plan).unwrap();

    let error =
        materialize_rust_source_provider_with_route_plan(&recipe, Some(&explicit_plan), &output, &scratch, false)
            .unwrap_err();

    assert!(error.to_string().contains("not x86_64 little-endian ELF64"));
    assert!(!dir.path().join(RUST_SOURCE_PROVIDER_PLAN_FILE).exists());
    assert!(scratch.join(RUSTC_STAGE1_BUILD_MANIFEST_FILE).is_file());
    assert!(!output.exists());
}

#[test]
fn materializer_generates_xpy_adapter_before_host_abi_admission() {
    let _guard = crate::process_env::lock_process_env();
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output = dir.path().join("out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "source-built recipe\n").unwrap();
    write_test_route_plan_with_xpy_adapters(dir.path());
    let error = materialize_rust_source_provider(&recipe, &output, &scratch, false).unwrap_err();
    assert!(error.to_string().contains("not x86_64 little-endian ELF64"));
    assert!(scratch.join(RUSTC_STAGE1_BUILD_DIR).join(RUSTC_STAGE1_GENERATED_BUILD_SCRIPT).is_file());
    assert!(scratch.join(RUSTC_STAGE1_OUTPUT_DIR).join(PROVIDER_RUSTC_RELATIVE_PATH).is_file());
    let config_path = scratch.join(RUSTC_STAGE1_BUILD_DIR).join(RUSTC_SOURCE_GENERATED_CONFIG_FILE);
    let config: toml::Value = toml::from_str(&fs::read_to_string(config_path).unwrap()).unwrap();
    assert_eq!(config["rust"]["lld"].as_bool(), Some(false));
    assert_eq!(config["rust"]["use-lld"].as_bool(), Some(false));
    assert!(!scratch.join(RUSTC_FINAL_DIR).exists());
    assert!(!output.exists());
}

#[test]
fn materializer_rejects_rust_source_without_stage_script_or_xpy_without_output() {
    let _guard = crate::process_env::lock_process_env();
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output = dir.path().join("out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "source-built recipe\n").unwrap();
    write_test_route_plan_missing_rust191_adapter(dir.path());

    let err = materialize_rust_source_provider(&recipe, &output, &scratch, false).unwrap_err();

    let message = err.to_string();
    assert!(message.contains("rustc stage1 source has no build script or x.py"));
    assert!(!output.exists());
    assert!(scratch.join(RUSTC_STAGE1_PLAN_FILE).is_file());
    assert!(scratch.join(RUSTC_STAGE1_BUILD_LOG_FILE).is_file());
    let rustc_stage1_log = fs::read_to_string(scratch.join(RUSTC_STAGE1_BUILD_LOG_FILE)).unwrap();
    assert!(rustc_stage1_log.contains("rustc stage1 source has no build script or x.py"));
    assert!(!scratch.join(RUSTC_STAGE1_BUILD_DIR).join(RUSTC_STAGE1_GENERATED_BUILD_SCRIPT).exists());
}

#[test]
fn materializer_rejects_existing_output_before_scratch_work() {
    let _guard = crate::process_env::lock_process_env();
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output = dir.path().join("out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "source-built recipe\n").unwrap();
    fs::create_dir(&output).unwrap();
    write_test_route_plan(dir.path());

    let err = materialize_rust_source_provider(&recipe, &output, &scratch, false).unwrap_err();

    assert!(err.to_string().contains("already exists"));
    assert!(!scratch.join(FIRST_STAGE_SCRIPT_FILE).exists());
    assert!(output.is_dir());
}

#[test]
fn materializer_rejects_missing_route_plan_without_output() {
    let _guard = crate::process_env::lock_process_env();
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output = dir.path().join("out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "blocked recipe\n").unwrap();

    let err = materialize_rust_source_provider(&recipe, &output, &scratch, false).unwrap_err();

    assert!(err.to_string().contains(RUST_SOURCE_PROVIDER_PLAN_FILE));
    assert!(!output.exists());
    assert!(!scratch.join(FIRST_STAGE_SCRIPT_FILE).exists());
}

#[test]
fn materializer_rejects_first_stage_source_digest_mismatch_without_output() {
    let _guard = crate::process_env::lock_process_env();
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output = dir.path().join("out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "blocked recipe\n").unwrap();
    write_test_route_plan_with_mrustc_sha(dir.path(), &sample_sha256_hex('d'));

    let err = materialize_rust_source_provider(&recipe, &output, &scratch, false).unwrap_err();

    let message = err.to_string();
    assert!(message.contains("digest mismatch"));
    assert!(message.contains("mrustc-0.12.0"));
    assert!(!output.exists());
    assert!(!scratch.join(FIRST_STAGE_SOURCES_MANIFEST_FILE).exists());
}

#[test]
fn materializer_rejects_rustc_stage1_source_digest_mismatch_without_output() {
    let _guard = crate::process_env::lock_process_env();
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output = dir.path().join("out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "blocked recipe\n").unwrap();
    write_test_route_plan_with_rust191_sha(dir.path(), &sample_sha256_hex('e'));

    let err = materialize_rust_source_provider(&recipe, &output, &scratch, false).unwrap_err();

    let message = err.to_string();
    assert!(message.contains("digest mismatch"));
    assert!(message.contains("rust-1.91.1"));
    assert!(!output.exists());
    assert!(scratch.join(FIRST_STAGE_PROVIDER_CANDIDATE_MANIFEST_FILE).is_file());
    assert!(scratch.join(RUSTC_STAGE1_PLAN_FILE).is_file());
    assert!(!scratch.join(RUSTC_STAGE1_SOURCES_MANIFEST_FILE).exists());
    assert!(!scratch.join(RUSTC_STAGE1_PROVIDER_CANDIDATE_MANIFEST_FILE).exists());
}

#[cfg(unix)]
#[test]
fn first_stage_script_fails_when_sources_removed_after_materialization() {
    let _guard = crate::process_env::lock_process_env();
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output = dir.path().join("out");
    let scratch = dir.path().join("scratch");
    fs::write(&recipe, "source-built recipe\n").unwrap();
    write_test_route_plan(dir.path());
    let error = materialize_rust_source_provider(&recipe, &output, &scratch, false).unwrap_err();
    assert!(error.to_string().contains("not x86_64 little-endian ELF64"));
    fs::remove_dir_all(scratch.join(FIRST_STAGE_SOURCE_DIR).join("mrustc-0.12.0")).unwrap();

    let status = Command::new(scratch.join(FIRST_STAGE_SCRIPT_FILE)).status().unwrap();

    assert_eq!(status.code(), Some(FIRST_STAGE_MISSING_SOURCE_EXIT_CODE));
    assert!(!output.exists());
}

#[test]
fn directory_validator_accepts_complete_fake_provider() {
    let dir = tempfile::tempdir().unwrap();
    let metadata = write_fake_provider(dir.path());

    let validation = validate_materialized_rust_source_provider(dir.path()).unwrap();

    assert_eq!(validation.metadata_path, dir.path().join(RUST_SOURCE_PROVIDER_METADATA_PATH));
    assert_eq!(validation.validation.artifact_count, metadata.artifacts.len());
    assert_eq!(validation.validation.source_count, metadata.sources.len());
    assert_eq!(validation.validation.receipt_count, metadata.build_receipts.len());
    assert!(!validation.metadata_digest_blake3.is_empty());
}

#[test]
fn directory_validator_rejects_artifact_digest_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    write_fake_provider(dir.path());
    fs::write(dir.path().join("bin/rustc"), b"changed").unwrap();

    let err = validate_materialized_rust_source_provider(dir.path()).unwrap_err();

    assert!(err.to_string().contains("digest mismatch"));
}

#[test]
fn directory_validator_rejects_nix_rustc_wrapper_even_with_matching_digest() {
    let dir = tempfile::tempdir().unwrap();
    let wrapper = b"#!/bin/sh\nexec /nix/store/example-rust-default/bin/rustc \"$@\"\n";
    write_fake_provider(dir.path());
    write_bytes(dir.path(), "bin/rustc", wrapper);
    refresh_fake_receipt_and_metadata(dir.path());

    let err = validate_materialized_rust_source_provider(dir.path()).unwrap_err();
    let message = err.to_string();

    assert!(message.contains("disallowed Rust provider marker"));
    assert!(message.contains("'nix'"));
}

#[test]
fn import_provider_copies_validated_provider() {
    let dir = tempfile::tempdir().unwrap();
    let import_dir = dir.path().join("import");
    let output_dir = dir.path().join("output");
    fs::create_dir(&import_dir).unwrap();
    let metadata = write_fake_provider(&import_dir);

    let imported = import_rust_source_provider(&import_dir, &output_dir).unwrap();

    assert_eq!(imported.input_path, import_dir);
    assert_eq!(imported.output_path, output_dir);
    assert_eq!(imported.validation.validation.artifact_count, metadata.artifacts.len());
    assert!(imported.output_path.join("bin/rustc").is_file());
    assert!(imported.output_path.join(RUST_SOURCE_PROVIDER_METADATA_PATH).is_file());
}

#[test]
fn import_provider_rejects_prebuilt_metadata_without_output() {
    let dir = tempfile::tempdir().unwrap();
    let import_dir = dir.path().join("import");
    let output_dir = dir.path().join("output");
    fs::create_dir(&import_dir).unwrap();
    let mut metadata = write_fake_provider(&import_dir);
    metadata.provenance.uses_prebuilt_rust = true;
    write_json(&import_dir.join(RUST_SOURCE_PROVIDER_METADATA_PATH), &metadata).unwrap();

    let err = import_rust_source_provider(&import_dir, &output_dir).unwrap_err();

    assert!(
        err.to_string().contains("disallowed Rust provider marker") || err.to_string().contains("uses prebuilt Rust")
    );
    assert!(!output_dir.exists());
}

#[test]
fn import_provider_rejects_existing_output_without_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let import_dir = dir.path().join("import");
    let output_dir = dir.path().join("output");
    fs::create_dir(&import_dir).unwrap();
    fs::create_dir(&output_dir).unwrap();
    write_fake_provider(&import_dir);

    let err = import_rust_source_provider(&import_dir, &output_dir).unwrap_err();

    assert!(err.to_string().contains("already exists"));
    assert!(output_dir.exists());
}

#[test]
fn import_provider_rejects_malformed_receipt_without_output() {
    let dir = tempfile::tempdir().unwrap();
    let import_dir = dir.path().join("import");
    let output_dir = dir.path().join("output");
    fs::create_dir(&import_dir).unwrap();
    write_fake_provider(&import_dir);
    fs::write(import_dir.join("share/mantle-rust-provider/receipts/build.json"), b"not-json").unwrap();

    let err = import_rust_source_provider(&import_dir, &output_dir).unwrap_err();

    assert!(err.to_string().contains("provider receipt"));
    assert!(!output_dir.exists());
}

#[cfg(unix)]
#[test]
fn first_stage_wrapper_normalization_makes_mrustc_rustc_env_clear_safe() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    let output_path = dir.path().join("smoke.rlib");
    fs::create_dir_all(provider_dir.join("bin")).unwrap();
    write_bytes(
        &provider_dir,
        PROVIDER_RUSTC_RELATIVE_PATH,
        b"#!/bin/sh\nd=$(dirname $0)\nLD_LIBRARY_PATH=/old/build/prefix/lib $d/rustc_binary \"$@\"\n",
    );
    write_bytes(&provider_dir, PROVIDER_MRUSTC_RUSTC_BINARY_RELATIVE_PATH, synthetic_rustc_script(None).as_bytes());
    make_executable(&provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH));
    make_executable(&provider_dir.join(PROVIDER_MRUSTC_RUSTC_BINARY_RELATIVE_PATH));

    normalize_first_stage_provider_wrappers(&provider_dir, HOST_TRIPLE).unwrap();
    let wrapper = fs::read_to_string(provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH)).unwrap();
    let rustc_args = [OsString::from("-o"), output_path.as_os_str().to_os_string()];
    let output =
        run_smoke_rustc_with_bounded_launch_retry(&provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH), &rustc_args)
            .unwrap();

    assert!(!wrapper.contains(MRUSTC_RUSTC_WRAPPER_DIRNAME_MARKER));
    assert!(wrapper.contains("self_dir=${self%/*}"));
    assert!(wrapper.contains("LD_LIBRARY_PATH=\"$ld_path\""));
    assert!(wrapper.contains(PROVIDER_MRUSTC_RUSTC_SYSROOT_BINARY_BASENAME));
    assert!(wrapper.contains("--sysroot \"$root_dir\""));
    assert!(
        fs::symlink_metadata(provider_dir.join(PROVIDER_MRUSTC_RUSTC_SYSROOT_BINARY_RELATIVE_PATH))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(output.status.success(), "stderr={}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(fs::read(&output_path).unwrap(), SYNTHETIC_RLIB_BYTES);
}

#[cfg(unix)]
#[test]
fn first_stage_wrapper_normalization_rejects_missing_rustc_binary() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    fs::create_dir_all(provider_dir.join("bin")).unwrap();
    write_bytes(
        &provider_dir,
        PROVIDER_RUSTC_RELATIVE_PATH,
        b"#!/bin/sh\nd=$(dirname $0)\nLD_LIBRARY_PATH=/old/build/prefix/lib $d/rustc_binary \"$@\"\n",
    );

    let err = normalize_first_stage_provider_wrappers(&provider_dir, HOST_TRIPLE).unwrap_err();
    let wrapper = fs::read_to_string(provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH)).unwrap();

    assert!(err.to_string().contains("references missing"));
    assert!(wrapper.contains(MRUSTC_RUSTC_WRAPPER_DIRNAME_MARKER));
    assert!(!provider_dir.join(PROVIDER_MRUSTC_RUSTC_BINARY_RELATIVE_PATH).exists());
}

#[cfg(unix)]
#[test]
fn first_stage_proc_macro_rustc_install_writes_relocatable_loader_wrapper() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    let dynamic_rustc = dir.path().join("dynamic-rustc");
    let runtime_loader = dir.path().join("libc.so");
    let mut dynamic_rustc_bytes = ELF_MAGIC.to_vec();
    dynamic_rustc_bytes.extend_from_slice(b"dynamic rustc");
    fs::create_dir_all(provider_dir.join("bin")).unwrap();
    write_bytes(&provider_dir, PROVIDER_RUSTC_RELATIVE_PATH, b"old wrapper");
    fs::write(&dynamic_rustc, &dynamic_rustc_bytes).unwrap();
    fs::write(&runtime_loader, b"runtime loader").unwrap();
    fs::write(
        runtime_loader.with_file_name(FIRST_STAGE_TARGET_MUSL_LIBGCC_VERSIONED_SHARED_OBJECT),
        b"versioned shared libgcc runtime",
    )
    .unwrap();
    fs::write(
        runtime_loader.with_file_name(FIRST_STAGE_TARGET_MUSL_LIBGCC_SHARED_OBJECT),
        b"shared libgcc linker name",
    )
    .unwrap();

    install_first_stage_proc_macro_capable_rustc_from_paths(
        &provider_dir,
        &dynamic_rustc,
        &runtime_loader,
        FIRST_STAGE_MUSL_TRIPLE,
    )
    .unwrap();
    let wrapper = fs::read_to_string(provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH)).unwrap();

    assert!(wrapper.contains(FIRST_STAGE_PROC_MACRO_RUNTIME_LOADER_RELATIVE_PATH));
    assert!(wrapper.contains("exec \"$loader\" \"$self_dir/rustc_binary\""));
    assert!(wrapper.contains("--sysroot \"$root_dir\""));
    assert!(wrapper.contains("LD_LIBRARY_PATH=\"$ld_path\""));
    assert_eq!(
        fs::read(provider_dir.join(PROVIDER_MRUSTC_RUSTC_BINARY_RELATIVE_PATH)).unwrap(),
        dynamic_rustc_bytes
    );
    assert_eq!(
        fs::read(provider_dir.join(FIRST_STAGE_PROC_MACRO_RUNTIME_LOADER_RELATIVE_PATH)).unwrap(),
        b"runtime loader"
    );
    assert_eq!(
        fs::read(
            provider_dir
                .join(FIRST_STAGE_PROC_MACRO_RUNTIME_DIR)
                .join(FIRST_STAGE_TARGET_MUSL_LIBGCC_VERSIONED_SHARED_OBJECT)
        )
        .unwrap(),
        b"versioned shared libgcc runtime"
    );
    assert_eq!(
        fs::read(
            provider_dir
                .join(FIRST_STAGE_PROC_MACRO_RUNTIME_DIR)
                .join(FIRST_STAGE_TARGET_MUSL_LIBGCC_SHARED_OBJECT)
        )
        .unwrap(),
        b"shared libgcc linker name"
    );
    assert!(
        fs::symlink_metadata(provider_dir.join(PROVIDER_MRUSTC_RUSTC_SYSROOT_BINARY_RELATIVE_PATH))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn first_stage_proc_macro_rustc_install_rejects_missing_shared_libgcc_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    let dynamic_rustc = dir.path().join("dynamic-rustc");
    let runtime_loader = dir.path().join(FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT);
    let mut dynamic_rustc_bytes = ELF_MAGIC.to_vec();
    dynamic_rustc_bytes.extend_from_slice(b"dynamic rustc");
    fs::create_dir_all(provider_dir.join("bin")).unwrap();
    fs::write(&dynamic_rustc, &dynamic_rustc_bytes).unwrap();
    fs::write(&runtime_loader, b"runtime loader").unwrap();

    let err = install_first_stage_proc_macro_capable_rustc_from_paths(
        &provider_dir,
        &dynamic_rustc,
        &runtime_loader,
        FIRST_STAGE_MUSL_TRIPLE,
    )
    .unwrap_err();

    assert!(err.to_string().contains("dynamic runtime shared object is missing"));
    assert!(err.to_string().contains(FIRST_STAGE_TARGET_MUSL_LIBGCC_VERSIONED_SHARED_OBJECT));
    assert!(!provider_dir.join(PROVIDER_MRUSTC_RUSTC_BINARY_RELATIVE_PATH).exists());
}

#[test]
fn rustc_stage_dynamic_tool_wrapping_packages_matching_musl_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    let build_dir = dir.path().join("build");
    let runtime_source_dir = build_dir.join(RUSTC_SOURCE_TARGET_LINKER_RUNTIME_DIR);
    let runtime_loader = runtime_source_dir.join(FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT);
    fs::create_dir_all(&runtime_source_dir).unwrap();
    for spec in RUSTC_STAGE1_DYNAMIC_TOOL_SPECS {
        write_test_host_elf(&provider_dir.join(spec.relative_path), "/lib/ld-musl-x86_64.so.1");
    }
    fs::write(&runtime_loader, b"runtime loader").unwrap();
    fs::write(
        runtime_source_dir.join(FIRST_STAGE_TARGET_MUSL_LIBGCC_VERSIONED_SHARED_OBJECT),
        b"versioned shared libgcc runtime",
    )
    .unwrap();
    fs::write(runtime_source_dir.join(FIRST_STAGE_TARGET_MUSL_LIBGCC_SHARED_OBJECT), b"shared libgcc linker name")
        .unwrap();

    let selected = select_rustc_stage_runtime_loader(
        &provider_dir,
        &build_dir,
        FIRST_STAGE_MUSL_TRIPLE,
        RUSTC_STAGE1_DYNAMIC_TOOL_SPECS,
    )
    .unwrap();
    wrap_rustc_stage_provider_dynamic_tools(
        &provider_dir,
        &selected,
        FIRST_STAGE_MUSL_TRIPLE,
        RUSTC_STAGE1_DYNAMIC_TOOL_SPECS,
    )
    .unwrap();
    let rustc_wrapper = fs::read_to_string(provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH)).unwrap();
    let cargo_wrapper = fs::read_to_string(provider_dir.join(PROVIDER_CARGO_RELATIVE_PATH)).unwrap();

    assert!(rustc_wrapper.contains("--sysroot \"$root_dir\""));
    assert!(!cargo_wrapper.contains("--sysroot \"$root_dir\""));
    assert_eq!(
        read_rustc_stage_elf_interpreter(&provider_dir.join("bin/rustc.dynamic")).unwrap(),
        PathBuf::from("/lib/ld-musl-x86_64.so.1")
    );
    assert_eq!(
        read_rustc_stage_elf_interpreter(&provider_dir.join("bin/cargo.dynamic")).unwrap(),
        PathBuf::from("/lib/ld-musl-x86_64.so.1")
    );
    assert_eq!(
        fs::read(provider_dir.join(FIRST_STAGE_PROC_MACRO_RUNTIME_LOADER_RELATIVE_PATH)).unwrap(),
        b"runtime loader"
    );
    assert_eq!(
        fs::read(
            provider_dir
                .join(FIRST_STAGE_PROC_MACRO_RUNTIME_DIR)
                .join(FIRST_STAGE_TARGET_MUSL_LIBGCC_VERSIONED_SHARED_OBJECT)
        )
        .unwrap(),
        b"versioned shared libgcc runtime"
    );
}

#[test]
fn rustc_stage_dynamic_tool_wrapping_rejects_missing_shared_libgcc_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    let runtime_source_dir = dir.path().join("runtime-source");
    let runtime_loader = runtime_source_dir.join(FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT);
    fs::create_dir_all(provider_dir.join("bin")).unwrap();
    fs::create_dir_all(&runtime_source_dir).unwrap();
    fs::write(provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH), b"rustc binary").unwrap();
    fs::write(&runtime_loader, b"runtime loader").unwrap();
    let specs = [RustProviderDynamicToolSpec {
        relative_path: PROVIDER_RUSTC_RELATIVE_PATH,
        sysroot_mode: RustProviderDynamicToolSysrootMode::Inject,
    }];

    let err = wrap_rustc_stage_provider_dynamic_tools(&provider_dir, &runtime_loader, FIRST_STAGE_MUSL_TRIPLE, &specs)
        .unwrap_err();

    assert!(err.to_string().contains("dynamic runtime shared object is missing"));
    assert!(err.to_string().contains(FIRST_STAGE_TARGET_MUSL_LIBGCC_VERSIONED_SHARED_OBJECT));
    assert_eq!(fs::read(provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH)).unwrap(), b"rustc binary");
    assert!(!provider_dir.join("bin/rustc.dynamic").exists());
}

fn write_test_host_elf(path: &Path, interpreter: &str) {
    let mut bytes = vec![0_u8; 120];
    bytes[..4].copy_from_slice(&ELF_MAGIC);
    bytes[4..7].copy_from_slice(&[2, 1, 1]);
    bytes[16..18].copy_from_slice(&3_u16.to_le_bytes());
    bytes[18..20].copy_from_slice(&62_u16.to_le_bytes());
    bytes[32..40].copy_from_slice(&64_u64.to_le_bytes());
    bytes[52..54].copy_from_slice(&64_u16.to_le_bytes());
    bytes[54..56].copy_from_slice(&56_u16.to_le_bytes());
    bytes[56..58].copy_from_slice(&1_u16.to_le_bytes());
    bytes[64..68].copy_from_slice(&3_u32.to_le_bytes());
    bytes[72..80].copy_from_slice(&120_u64.to_le_bytes());
    bytes[96..104].copy_from_slice(&((interpreter.len() + 1) as u64).to_le_bytes());
    bytes.extend_from_slice(interpreter.as_bytes());
    bytes.push(0);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

#[test]
fn rust_stage_host_abi_selects_musl_loader_for_both_stage_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let provider = dir.path().join("provider");
    let build = dir.path().join("build");
    for spec in RUSTC_FINAL_DYNAMIC_TOOL_SPECS {
        write_test_host_elf(&provider.join(spec.relative_path), "/lib/ld-musl-x86_64.so.1");
    }
    let expected = build.join(RUSTC_SOURCE_TARGET_LINKER_RUNTIME_DIR).join(FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT);
    for specs in [RUSTC_STAGE1_DYNAMIC_TOOL_SPECS, RUSTC_FINAL_DYNAMIC_TOOL_SPECS] {
        let selected = select_rustc_stage_runtime_loader(&provider, &build, FIRST_STAGE_MUSL_TRIPLE, specs).unwrap();
        assert_eq!(selected, expected);
    }
}

#[test]
fn rust_stage_host_abi_rejects_gnu_loader_without_admitted_closure() {
    let dir = tempfile::tempdir().unwrap();
    let provider = dir.path().join("provider");
    let build = dir.path().join("build");
    for spec in RUSTC_FINAL_DYNAMIC_TOOL_SPECS {
        write_test_host_elf(&provider.join(spec.relative_path), "/nix/store/glibc/lib/ld-linux-x86-64.so.2");
    }
    for specs in [RUSTC_STAGE1_DYNAMIC_TOOL_SPECS, RUSTC_FINAL_DYNAMIC_TOOL_SPECS] {
        let error = select_rustc_stage_runtime_loader(&provider, &build, HOST_TRIPLE, specs).unwrap_err();
        assert!(error.to_string().contains("GNU host runtime closure is not explicitly admitted"));
        assert!(error.to_string().contains("ld-linux-x86-64.so.2"));
        assert!(!provider.join(FIRST_STAGE_PROC_MACRO_RUNTIME_LOADER_RELATIVE_PATH).exists());
    }
    write_test_host_elf(&provider.join(PROVIDER_CARGO_RELATIVE_PATH), "/lib/ld-musl-x86_64.so.1");
    let error =
        select_rustc_stage_runtime_loader(&provider, &build, HOST_TRIPLE, RUSTC_STAGE1_DYNAMIC_TOOL_SPECS).unwrap_err();
    assert!(error.to_string().contains("different ELF interpreters"));
}

#[test]
fn rust_stage_host_abi_rejects_malformed_elf_without_packaging() {
    let dir = tempfile::tempdir().unwrap();
    let provider = dir.path().join("provider");
    let tool = provider.join(PROVIDER_RUSTC_RELATIVE_PATH);
    write_test_host_elf(&tool, "/lib/ld-musl-x86_64.so.1");
    let mut bytes = fs::read(&tool).unwrap();
    bytes[96..104].copy_from_slice(&4097_u64.to_le_bytes());
    fs::write(&tool, bytes).unwrap();
    let error = read_rustc_stage_elf_interpreter(&tool).unwrap_err();
    assert!(error.to_string().contains("invalid PT_INTERP"));
}

#[test]
fn rust_stage_host_abi_observes_explicit_extracted_stage1_output() {
    let Some(root) = std::env::var_os("MANTLE_TEST_EXTRACTED_RUST_STAGE1_OUTPUT") else {
        eprintln!("skipping: no extracted Rust stage1 output supplied");
        return;
    };
    let provider = PathBuf::from(root);
    let rustc = read_rustc_stage_elf_interpreter(&provider.join(PROVIDER_RUSTC_RELATIVE_PATH)).unwrap();
    let cargo = read_rustc_stage_elf_interpreter(&provider.join(PROVIDER_CARGO_RELATIVE_PATH)).unwrap();
    assert_eq!(rustc, cargo);
    let error = select_rustc_stage_runtime_loader(&provider, &provider, HOST_TRIPLE, RUSTC_STAGE1_DYNAMIC_TOOL_SPECS)
        .unwrap_err();
    assert!(error.to_string().contains("GNU host runtime closure is not explicitly admitted"));
    assert_eq!(rustc.file_name(), Some(OsStr::new("ld-linux-x86-64.so.2")));
}

#[cfg(unix)]
#[test]
fn first_stage_proc_macro_rustc_wrapper_skips_duplicate_sysroot() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    let loader_path = provider_dir.join(FIRST_STAGE_PROC_MACRO_RUNTIME_LOADER_RELATIVE_PATH);
    let explicit_sysroot = dir.path().join("explicit-sysroot");
    fs::create_dir_all(provider_dir.join("bin")).unwrap();
    fs::create_dir_all(loader_path.parent().unwrap()).unwrap();
    fs::write(&loader_path, b"#!/bin/sh\nfor arg in \"$@\"; do printf '<%s>\\n' \"$arg\"; done\n").unwrap();
    fs::write(
        provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH),
        provider_local_dynamic_mrustc_rustc_wrapper(FIRST_STAGE_MUSL_TRIPLE),
    )
    .unwrap();
    make_executable(&loader_path);
    make_executable(&provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH));

    let implicit_output = Command::new(provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH)).output().unwrap();
    let explicit_output = Command::new(provider_dir.join(PROVIDER_RUSTC_RELATIVE_PATH))
        .arg("--sysroot")
        .arg(&explicit_sysroot)
        .output()
        .unwrap();
    let implicit_stdout = String::from_utf8(implicit_output.stdout).unwrap();
    let explicit_stdout = String::from_utf8(explicit_output.stdout).unwrap();
    let explicit_sysroot_line = format!("<{}>", explicit_sysroot.display());
    let provider_sysroot_line = format!("<{}>", provider_dir.display());

    assert!(implicit_output.status.success());
    assert!(explicit_output.status.success());
    assert!(implicit_stdout.contains("<--sysroot>"));
    assert!(implicit_stdout.contains(&provider_sysroot_line));
    assert!(explicit_stdout.contains("<--sysroot>"));
    assert!(explicit_stdout.contains(&explicit_sysroot_line));
    assert!(!explicit_stdout.contains(&provider_sysroot_line));
    assert_eq!(explicit_stdout.lines().filter(|line| *line == "<--sysroot>").count(), 1);
}

#[test]
fn first_stage_proc_macro_rustc_install_rejects_missing_runtime_loader() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    let dynamic_rustc = dir.path().join("dynamic-rustc");
    let missing_runtime_loader = dir.path().join("missing-libc.so");
    fs::create_dir_all(provider_dir.join("bin")).unwrap();
    fs::write(&dynamic_rustc, b"dynamic rustc").unwrap();

    let err = install_first_stage_proc_macro_capable_rustc_from_paths(
        &provider_dir,
        &dynamic_rustc,
        &missing_runtime_loader,
        FIRST_STAGE_MUSL_TRIPLE,
    )
    .unwrap_err();

    assert!(err.to_string().contains("proc-macro runtime loader is missing"));
    assert!(!provider_dir.join(FIRST_STAGE_PROC_MACRO_RUNTIME_LOADER_RELATIVE_PATH).exists());
    assert!(!provider_dir.join(PROVIDER_MRUSTC_RUSTC_BINARY_RELATIVE_PATH).exists());
}

#[cfg(unix)]
#[test]
fn smoke_provider_runs_synthetic_rustc_after_validation() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    let scratch_dir = dir.path().join("scratch");
    fs::create_dir(&provider_dir).unwrap();
    write_synthetic_smoke_provider(&provider_dir, None);

    let smoke = smoke_rust_source_provider(&provider_dir, &scratch_dir).unwrap();

    assert_eq!(smoke.provider_path, provider_dir);
    assert_eq!(smoke.scratch_dir, scratch_dir);
    assert_eq!(smoke.target_triple, HOST_TRIPLE);
    assert!(smoke.rustc_path.ends_with("bin/rustc"));
    assert!(smoke.source_path.ends_with(SMOKE_SOURCE_FILE));
    assert!(smoke.output_path.ends_with(SMOKE_OUTPUT_FILE));
    assert_eq!(smoke.output_digest_blake3, blake3::hash(SYNTHETIC_RLIB_BYTES).to_hex().to_string());
    assert!(smoke.stdout.contains("synthetic rustc smoke"));
    assert!(smoke.stderr.is_empty());
}

#[test]
fn smoke_rustc_args_do_not_duplicate_provider_wrapper_sysroot() {
    let provider_dir = PathBuf::from("provider");
    let scratch_dir = PathBuf::from("scratch");
    let plan = RustSourceProviderSmokePlan {
        provider_dir: provider_dir.clone(),
        scratch_dir: scratch_dir.clone(),
        rustc_path: provider_dir.join("bin/rustc"),
        source_path: scratch_dir.join(SMOKE_SOURCE_FILE),
        output_path: scratch_dir.join(SMOKE_OUTPUT_FILE),
        target_triple: TARGET_TRIPLE.to_string(),
    };

    let args = smoke_rustc_args(&plan);

    assert!(!args.iter().any(|arg| arg == "--sysroot"));
    assert!(!args.iter().any(|arg| arg.to_string_lossy().starts_with("--sysroot=")));
    assert!(args.iter().any(|arg| arg == "--target"));
    assert!(args.iter().any(|arg| arg == TARGET_TRIPLE));
    assert!(args.iter().any(|arg| arg == SMOKE_CRATE_NAME));
    assert!(args.iter().any(|arg| arg.to_string_lossy().ends_with(SMOKE_OUTPUT_FILE)));
}

#[cfg(unix)]
#[test]
fn smoke_evidence_persists_summary_output_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    let scratch_dir = dir.path().join("scratch");
    let evidence_dir = dir.path().join("evidence");
    fs::create_dir(&provider_dir).unwrap();
    write_synthetic_smoke_provider(&provider_dir, None);
    let validation = validate_materialized_rust_source_provider(&provider_dir).unwrap();
    let smoke = smoke_rust_source_provider(&provider_dir, &scratch_dir).unwrap();

    let evidence = persist_rust_source_provider_smoke_evidence(&evidence_dir, &smoke, &validation).unwrap();
    let summary: serde_json::Value = serde_json::from_slice(&fs::read(&evidence.summary_path).unwrap()).unwrap();

    assert_eq!(evidence.evidence_dir, evidence_dir);
    assert_eq!(evidence.output_digest_blake3, smoke.output_digest_blake3);
    assert_eq!(evidence.metadata_digest_blake3, validation.metadata_digest_blake3);
    assert_eq!(summary["schema"], SMOKE_EVIDENCE_SCHEMA);
    assert_eq!(summary["output_digest_blake3"], smoke.output_digest_blake3);
    assert_eq!(fs::read_to_string(&evidence.stdout_path).unwrap(), smoke.stdout);
    assert_eq!(fs::read_to_string(&evidence.stderr_path).unwrap(), smoke.stderr);
    assert_eq!(fs::read(&evidence.output_path).unwrap(), SYNTHETIC_RLIB_BYTES);
    assert_eq!(content_digest_blake3(&evidence.metadata_path).unwrap(), validation.metadata_digest_blake3);
}

#[cfg(unix)]
#[test]
fn smoke_evidence_rejects_tampered_smoke_output() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    let scratch_dir = dir.path().join("scratch");
    let evidence_dir = dir.path().join("evidence");
    fs::create_dir(&provider_dir).unwrap();
    write_synthetic_smoke_provider(&provider_dir, None);
    let validation = validate_materialized_rust_source_provider(&provider_dir).unwrap();
    let smoke = smoke_rust_source_provider(&provider_dir, &scratch_dir).unwrap();
    fs::write(&smoke.output_path, b"tampered").unwrap();

    let err = persist_rust_source_provider_smoke_evidence(&evidence_dir, &smoke, &validation).unwrap_err();

    assert!(err.to_string().contains("copied smoke output digest mismatch"));
    assert!(!evidence_dir.join(SMOKE_EVIDENCE_SUMMARY_FILE).exists());
}

#[cfg(unix)]
#[test]
fn smoke_provider_rejects_invalid_metadata_before_launch() {
    let dir = tempfile::tempdir().unwrap();
    let provider_dir = dir.path().join("provider");
    let scratch_dir = dir.path().join("scratch");
    let sentinel_path = dir.path().join("launched");
    fs::create_dir(&provider_dir).unwrap();
    let mut metadata = write_synthetic_smoke_provider(&provider_dir, Some(&sentinel_path));
    metadata.provenance.uses_prebuilt_rust = true;
    write_json(&provider_dir.join(RUST_SOURCE_PROVIDER_METADATA_PATH), &metadata).unwrap();

    let err = smoke_rust_source_provider(&provider_dir, &scratch_dir).unwrap_err();

    assert!(
        err.to_string().contains("disallowed Rust provider marker") || err.to_string().contains("uses prebuilt Rust")
    );
    assert!(!sentinel_path.exists());
    assert!(!scratch_dir.join(SMOKE_OUTPUT_FILE).exists());
}

fn write_test_route_plan(root: &Path) {
    let sources = write_test_source_archives(root);
    write_test_route_plan_with_sources(root, &sources, &sources.mrustc_sha256_hex);
}

fn write_test_musl_host_route_plan(root: &Path) {
    write_test_route_plan(root);
    rewrite_test_route_plan_to_musl_host(root);
}

fn rewrite_test_route_plan_to_musl_host(root: &Path) {
    let route_path = root.join(RUST_SOURCE_PROVIDER_PLAN_FILE);
    let gnu_host_rustlib = provider_rustlib_relative_path(HOST_TRIPLE);
    let musl_host_rustlib = provider_rustlib_relative_path(TARGET_TRIPLE);
    let text = fs::read_to_string(&route_path)
        .unwrap()
        .replace("host_triple = \"x86_64-unknown-linux-gnu\"", "host_triple = \"x86_64-unknown-linux-musl\"")
        .replace(
            &format!("{{ role = \"host-rustlib\", path = \"{gnu_host_rustlib}\" }}"),
            &format!("{{ role = \"host-rustlib\", path = \"{musl_host_rustlib}\" }}"),
        );
    fs::write(route_path, text).unwrap();
}

fn write_test_route_plan_with_xpy_adapters(root: &Path) {
    let sources = write_test_source_archives_with_xpy_adapters(root);
    write_test_route_plan_with_sources(root, &sources, &sources.mrustc_sha256_hex);
}

fn write_test_route_plan_missing_rust191_adapter(root: &Path) {
    let mut sources = write_test_source_archives(root);
    let rust191_path = root.join("test-source-archives").join("rust-1.91.1.tar.gz");
    write_minimal_test_source_archive(&rust191_path, "rust-1.91.1", b"rust 1.91.1 source without adapter\n");
    sources.rust191_sha256_hex = sha256_file_hex(&rust191_path);
    write_test_route_plan_with_sources(root, &sources, &sources.mrustc_sha256_hex);
}

fn write_test_route_plan_with_mrustc_sha(root: &Path, mrustc_sha256_hex: &str) {
    let sources = write_test_source_archives(root);
    write_test_route_plan_with_source_shas(
        root,
        &sources,
        mrustc_sha256_hex,
        &sources.rust191_sha256_hex,
        &sources.rust192_sha256_hex,
        &sources.rust193_sha256_hex,
        &sources.rust194_sha256_hex,
    );
}

fn write_test_route_plan_with_rust191_sha(root: &Path, rust191_sha256_hex: &str) {
    let sources = write_test_source_archives(root);
    write_test_route_plan_with_source_shas(
        root,
        &sources,
        &sources.mrustc_sha256_hex,
        rust191_sha256_hex,
        &sources.rust192_sha256_hex,
        &sources.rust193_sha256_hex,
        &sources.rust194_sha256_hex,
    );
}

fn write_test_route_plan_with_sources(root: &Path, sources: &TestSourceArchives, mrustc_sha256_hex: &str) {
    write_test_route_plan_with_source_shas(
        root,
        sources,
        mrustc_sha256_hex,
        &sources.rust191_sha256_hex,
        &sources.rust192_sha256_hex,
        &sources.rust193_sha256_hex,
        &sources.rust194_sha256_hex,
    )
}

fn write_test_route_plan_with_source_shas(
    root: &Path,
    sources: &TestSourceArchives,
    mrustc_sha256_hex: &str,
    rust191_sha256_hex: &str,
    rust192_sha256_hex: &str,
    rust193_sha256_hex: &str,
    rust194_sha256_hex: &str,
) {
    let text = r#"
let Source = {
  id | String,
  kind | String,
  name | String,
  version | String,
  url | String,
  sha256_hex | String,
} in
let Stage = {
  id | String,
  kind | String,
  source_ids | Array String,
  bootstrap_stage_id | String,
  rust_version | String,
  outputs | Array String,
  notes | Array String,
} in
let Output = {
  role | String,
  path | String,
} in
let Policy = {
  source_built | Bool,
  uses_prebuilt_rust | Bool,
  forbids_prebuilt_rust | Bool,
  reference | String,
} in
let Plan = {
  schema | String,
  provider_id | String,
  route | String,
  host_triple | String,
  target_triple | String,
  final_version | String,
  policy | Policy,
  sources | Array Source,
  stages | Array Stage,
  final_outputs | Array Output,
} in
{
  schema = "mantle-rust-source-provider-bootstrap-plan-v1",
  provider_id = "mantle-rust-source-provider",
  route = "mrustc-source-route",
  host_triple = "x86_64-unknown-linux-gnu",
  target_triple = "x86_64-unknown-linux-musl",
  final_version = "1.94.0",
  policy = {
    source_built = true,
    uses_prebuilt_rust = false,
    forbids_prebuilt_rust = true,
    reference = "stagex route",
  },
  sources = [
    {
      id = "mrustc-0.12.0",
      kind = "tarball",
      name = "mrustc-source",
      version = "0.12.0",
      url = "__MRUSTC_URL__",
      sha256_hex = "__MRUSTC_SHA256__",
    },
    {
      id = "rust-1.90.0",
      kind = "tarball",
      name = "rust-compiler-source",
      version = "1.90.0",
      url = "__RUST190_URL__",
      sha256_hex = "__RUST190_SHA256__",
    },
    {
      id = "rust-1.91.1",
      kind = "tarball",
      name = "rust-compiler-source",
      version = "1.91.1",
      url = "__RUST191_URL__",
      sha256_hex = "__RUST191_SHA256__",
    },
    {
      id = "rust-1.92.0",
      kind = "tarball",
      name = "rust-compiler-source",
      version = "1.92.0",
      url = "__RUST192_URL__",
      sha256_hex = "__RUST192_SHA256__",
    },
    {
      id = "rust-1.93.1",
      kind = "tarball",
      name = "rust-compiler-source",
      version = "1.93.1",
      url = "__RUST193_URL__",
      sha256_hex = "__RUST193_SHA256__",
    },
    {
      id = "rust-1.94.0",
      kind = "tarball",
      name = "rust-compiler-source",
      version = "1.94.0",
      url = "__RUST194_URL__",
      sha256_hex = "__RUST194_SHA256__",
    },
  ],
  stages = [
    {
      id = "mrustc-to-rust-1.90.0",
      kind = "mrustc-seed",
      source_ids = ["mrustc-0.12.0", "rust-1.90.0"],
      bootstrap_stage_id = "",
      rust_version = "1.90.0",
      outputs = ["rustc", "cargo", "host-rustlib", "target-rustlib"],
      notes = ["compile source stage"],
    },
    {
      id = "rust-1.91.1-stage1",
      kind = "rustc-stage1",
      source_ids = ["rust-1.91.1"],
      bootstrap_stage_id = "mrustc-to-rust-1.90.0",
      rust_version = "1.91.1",
      outputs = ["rustc", "cargo", "host-rustlib", "target-rustlib"],
      notes = ["advance one Rust source release after mrustc"],
    },
    {
      id = "rust-1.92.0-stage1",
      kind = "rustc-stage1",
      source_ids = ["rust-1.92.0"],
      bootstrap_stage_id = "rust-1.91.1-stage1",
      rust_version = "1.92.0",
      outputs = ["rustc", "cargo", "host-rustlib", "target-rustlib"],
      notes = ["advance one chained Rust source release"],
    },
    {
      id = "rust-1.93.1-stage1",
      kind = "rustc-stage1",
      source_ids = ["rust-1.93.1"],
      bootstrap_stage_id = "rust-1.92.0-stage1",
      rust_version = "1.93.1",
      outputs = ["rustc", "cargo", "host-rustlib", "target-rustlib"],
      notes = ["advance final chained Rust source release before final provider"],
    },
    {
      id = "rust-1.94.0-final",
      kind = "rustc-final",
      source_ids = ["rust-1.94.0"],
      bootstrap_stage_id = "rust-1.93.1-stage1",
      rust_version = "1.94.0",
      outputs = ["rustc", "cargo", "rustdoc", "host-rustlib", "target-rustlib", "provider-receipt"],
      notes = ["install provider metadata and receipts"],
    },
  ],
  final_outputs = [
    { role = "rustc", path = "bin/rustc" },
    { role = "cargo", path = "bin/cargo" },
    { role = "rustdoc", path = "bin/rustdoc" },
    { role = "host-rustlib", path = "lib/rustlib/x86_64-unknown-linux-gnu/lib" },
    { role = "target-rustlib", path = "lib/rustlib/x86_64-unknown-linux-musl/lib" },
    { role = "provider-receipt", path = "share/mantle-rust-provider/receipts/build.json" },
  ],
} | Plan
"#;
    let text = text
        .replace("__MRUSTC_URL__", &sources.mrustc_url)
        .replace("__MRUSTC_SHA256__", mrustc_sha256_hex)
        .replace("__RUST190_URL__", &sources.rust190_url)
        .replace("__RUST190_SHA256__", &sources.rust190_sha256_hex)
        .replace("__RUST191_URL__", &sources.rust191_url)
        .replace("__RUST191_SHA256__", rust191_sha256_hex)
        .replace("__RUST192_URL__", &sources.rust192_url)
        .replace("__RUST192_SHA256__", rust192_sha256_hex)
        .replace("__RUST193_URL__", &sources.rust193_url)
        .replace("__RUST193_SHA256__", rust193_sha256_hex)
        .replace("__RUST194_URL__", &sources.rust194_url)
        .replace("__RUST194_SHA256__", rust194_sha256_hex);
    fs::write(root.join(RUST_SOURCE_PROVIDER_PLAN_FILE), text).unwrap();
}

struct TestSourceArchives {
    mrustc_url: String,
    mrustc_sha256_hex: String,
    rust190_url: String,
    rust190_sha256_hex: String,
    rust191_url: String,
    rust191_sha256_hex: String,
    rust192_url: String,
    rust192_sha256_hex: String,
    rust193_url: String,
    rust193_sha256_hex: String,
    rust194_url: String,
    rust194_sha256_hex: String,
}

fn write_test_source_archives(root: &Path) -> TestSourceArchives {
    write_test_source_archives_with_adapter(root, false)
}

fn write_test_source_archives_with_xpy_adapters(root: &Path) -> TestSourceArchives {
    write_test_source_archives_with_adapter(root, true)
}

fn write_test_source_archives_with_mrustc_run_rustc_makefile(
    root: &Path,
    run_rustc_makefile: &[u8],
) -> TestSourceArchives {
    let mut sources = write_test_source_archives(root);
    let mrustc_path = root.join("test-source-archives").join("mrustc-0.12.0.tar.gz");
    write_test_mrustc_source_archive(&mrustc_path, run_rustc_makefile);
    sources.mrustc_url = url::Url::from_file_path(&mrustc_path).unwrap().to_string();
    sources.mrustc_sha256_hex = sha256_file_hex(&mrustc_path);
    sources
}

fn write_test_source_archives_with_adapter(root: &Path, use_xpy_adapters: bool) -> TestSourceArchives {
    let archive_dir = root.join("test-source-archives");
    fs::create_dir_all(&archive_dir).unwrap();
    let mrustc_path = archive_dir.join("mrustc-0.12.0.tar.gz");
    let rust190_path = archive_dir.join("rust-1.90.0.tar.gz");
    let rust191_path = archive_dir.join("rust-1.91.1.tar.gz");
    let rust192_path = archive_dir.join("rust-1.92.0.tar.gz");
    let rust193_path = archive_dir.join("rust-1.93.1.tar.gz");
    let rust194_path = archive_dir.join("rust-1.94.0.tar.gz");
    write_test_source_archive(&mrustc_path, "mrustc-0.12.0", b"mrustc seed source\n", use_xpy_adapters);
    write_test_source_archive(&rust190_path, "rust-1.90.0", b"rust 1.90 source\n", use_xpy_adapters);
    write_test_source_archive(&rust191_path, "rust-1.91.1", b"rust 1.91.1 source\n", use_xpy_adapters);
    write_test_source_archive(&rust192_path, "rust-1.92.0", b"rust 1.92.0 source\n", use_xpy_adapters);
    write_test_source_archive(&rust193_path, "rust-1.93.1", b"rust 1.93.1 source\n", use_xpy_adapters);
    write_test_source_archive(&rust194_path, "rust-1.94.0", b"rust 1.94 source\n", use_xpy_adapters);
    TestSourceArchives {
        mrustc_url: url::Url::from_file_path(&mrustc_path).unwrap().to_string(),
        mrustc_sha256_hex: sha256_file_hex(&mrustc_path),
        rust190_url: url::Url::from_file_path(&rust190_path).unwrap().to_string(),
        rust190_sha256_hex: sha256_file_hex(&rust190_path),
        rust191_url: url::Url::from_file_path(&rust191_path).unwrap().to_string(),
        rust191_sha256_hex: sha256_file_hex(&rust191_path),
        rust192_url: url::Url::from_file_path(&rust192_path).unwrap().to_string(),
        rust192_sha256_hex: sha256_file_hex(&rust192_path),
        rust193_url: url::Url::from_file_path(&rust193_path).unwrap().to_string(),
        rust193_sha256_hex: sha256_file_hex(&rust193_path),
        rust194_url: url::Url::from_file_path(&rust194_path).unwrap().to_string(),
        rust194_sha256_hex: sha256_file_hex(&rust194_path),
    }
}

fn write_minimal_test_source_archive(path: &Path, top_dir: &str, readme: &[u8]) {
    let file = File::create(path).unwrap();
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    append_test_tar_file(&mut builder, &format!("{top_dir}/README.txt"), readme);
    builder.finish().unwrap();
    let encoder = builder.into_inner().unwrap();
    encoder.finish().unwrap();
}

fn write_test_mrustc_source_archive(path: &Path, run_rustc_makefile: &[u8]) {
    let top_dir = "mrustc-0.12.0";
    let file = File::create(path).unwrap();
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    append_test_tar_file(&mut builder, &format!("{top_dir}/README.txt"), b"mrustc seed source\n");
    append_test_tar_file(&mut builder, &format!("{top_dir}/{FIRST_STAGE_MAKEFILE}"), test_mrustc_makefile());
    append_test_tar_file(
        &mut builder,
        &format!("{top_dir}/{FIRST_STAGE_MINICARGO_MAKEFILE}"),
        test_mrustc_minicargo_makefile(),
    );
    append_test_tar_file(
        &mut builder,
        &format!("{top_dir}/{FIRST_STAGE_RUN_RUSTC_DIR}/{FIRST_STAGE_MAKEFILE}"),
        run_rustc_makefile,
    );
    append_test_tar_file(
        &mut builder,
        &format!("{top_dir}/{FIRST_STAGE_MINICARGO_BUILD_SOURCE}"),
        test_mrustc_minicargo_build_source(),
    );
    builder.finish().unwrap();
    let encoder = builder.into_inner().unwrap();
    encoder.finish().unwrap();
}

fn write_test_source_archive(path: &Path, top_dir: &str, readme: &[u8], use_xpy_adapters: bool) {
    let file = File::create(path).unwrap();
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    append_test_tar_file(&mut builder, &format!("{top_dir}/README.txt"), readme);
    if use_xpy_adapters && matches!(top_dir, "rust-1.91.1" | "rust-1.92.0" | "rust-1.93.1" | "rust-1.94.0") {
        append_test_tar_file(
            &mut builder,
            &format!("{top_dir}/{RUSTC_SOURCE_BOOTSTRAP_MANIFEST}"),
            b"[package]\nname = \"bootstrap\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
    }
    if top_dir == "rust-1.90.0" {
        append_test_tar_file(
            &mut builder,
            &format!("{top_dir}/{FIRST_STAGE_RUSTC_DRIVER_MANIFEST_SUFFIX}"),
            test_rustc_driver_manifest(),
        );
    }
    if top_dir.starts_with(FIRST_STAGE_MRUSTC_SOURCE_PREFIX) {
        append_test_tar_file(&mut builder, &format!("{top_dir}/{FIRST_STAGE_MAKEFILE}"), test_mrustc_makefile());
        append_test_tar_file(
            &mut builder,
            &format!("{top_dir}/{FIRST_STAGE_MINICARGO_MAKEFILE}"),
            test_mrustc_minicargo_makefile(),
        );
        append_test_tar_file(
            &mut builder,
            &format!("{top_dir}/{FIRST_STAGE_RUN_RUSTC_DIR}/{FIRST_STAGE_MAKEFILE}"),
            test_mrustc_run_rustc_makefile(),
        );
        append_test_tar_file(
            &mut builder,
            &format!("{top_dir}/{FIRST_STAGE_MINICARGO_BUILD_SOURCE}"),
            test_mrustc_minicargo_build_source(),
        );
    }
    if matches!(top_dir, "rust-1.91.1" | "rust-1.92.0" | "rust-1.93.1") {
        if use_xpy_adapters {
            append_test_tar_file_with_mode(
                &mut builder,
                &format!("{top_dir}/{RUSTC_SOURCE_XPY_SCRIPT}"),
                test_rustc_xpy_script(),
                SOURCE_ARCHIVE_EXECUTABLE_FILE_MODE,
            );
        } else {
            append_test_tar_file(
                &mut builder,
                &format!("{top_dir}/{RUSTC_STAGE1_SOURCE_BUILD_SCRIPT}"),
                test_rustc_stage1_build_script(),
            );
        }
    }
    if top_dir == "rust-1.94.0" {
        if use_xpy_adapters {
            append_test_tar_file_with_mode(
                &mut builder,
                &format!("{top_dir}/{RUSTC_SOURCE_XPY_SCRIPT}"),
                test_rustc_xpy_script(),
                SOURCE_ARCHIVE_EXECUTABLE_FILE_MODE,
            );
        } else {
            append_test_tar_file(
                &mut builder,
                &format!("{top_dir}/{RUSTC_FINAL_SOURCE_BUILD_SCRIPT}"),
                test_rustc_final_build_script(),
            );
        }
    }
    builder.finish().unwrap();
    let encoder = builder.into_inner().unwrap();
    encoder.finish().unwrap();
}

fn append_test_tar_file(builder: &mut tar::Builder<flate2::write::GzEncoder<File>>, path: &str, bytes: &[u8]) {
    append_test_tar_file_with_mode(builder, path, bytes, SOURCE_ARCHIVE_FILE_MODE);
}

fn append_test_tar_file_with_mode(
    builder: &mut tar::Builder<flate2::write::GzEncoder<File>>,
    path: &str,
    bytes: &[u8],
    mode: u32,
) {
    let mut header = tar::Header::new_gnu();
    header.set_size(u64::try_from(bytes.len()).unwrap());
    header.set_mode(mode);
    header.set_cksum();
    builder.append_data(&mut header, path, bytes).unwrap();
}

fn test_mrustc_makefile() -> &'static [u8] {
    b"all:\n\tmkdir -p bin\n\tprintf 'synthetic mrustc\\n' > bin/mrustc\n\tchmod +x bin/mrustc\n"
}

fn test_mrustc_minicargo_build_source() -> &'static [u8] {
    b"void synthetic_minicargo_build_source() {\n    auto out_dir = parent.get_output_dir(m_is_for_host).to_absolute() / parent.get_build_script_out(m_manifest);\n    env.push_back(\"OUT_DIR\", out_dir.str());\n    if( parent.is_rustc() ) {\n        args.push_back(\"-Z\");\n        args.push_back(\"force-unstable-if-unmarked\");\n    }\n}\n"
}

fn test_mrustc_minicargo_makefile() -> &'static [u8] {
    concat!(
            "bin/minicargo:\n",
            "\tmkdir -p bin\n",
            "\tprintf '%s\\n' '#!/bin/sh' 'set -eu' 'out=' 'prev=' 'for arg in \"$$@\"; do' '  if [ \"$$prev\" = \"--output-dir\" ]; then out=\"$$arg\"; prev=\"\"; continue; fi' '  if [ \"$$arg\" = \"--output-dir\" ]; then prev=\"--output-dir\"; continue; fi' 'done' 'if [ -z \"$$out\" ]; then echo missing-output-dir >&2; exit 2; fi' 'mkdir -p \"$$out\"' 'printf \"synthetic target std\\\\n\" > \"$$out/libstd.rlib\"' > bin/minicargo\n",
            "\tchmod +x bin/minicargo\n",
            "LLVM_CMAKE_OPTS += LLVM_ENABLE_ZLIB=OFF LLVM_ENABLE_TERMINFO=OFF LLVM_ENABLE_LIBEDIT=OFF WITH_POLLY=OFF\n",
            "$(RUSTCSRC)build/bin/llvm-config: $(RUSTCSRC)build/Makefile\n",
            "\t$Vcd $(RUSTCSRC)build && $(MAKE) -j $(PARLEVEL)\n",
            "RUSTCSRC:\n",
            "\tmkdir -p rustc-$${RUSTC_VERSION}-src/compiler/rustc_driver rustc-$${RUSTC_VERSION}-src/compiler/rustc_session/src\n",
            "\tprintf '%s\\n' '[package]' 'name = \"rustc_driver\"' 'version = \"0.0.0\"' 'edition = \"2024\"' '' '[lib]' 'crate-type = [\"dylib\"]' > rustc-$${RUSTC_VERSION}-src/compiler/rustc_driver/Cargo.toml\n",
            "\tprintf '%s\\n' 'impl Sysroot {' '    pub fn new(explicit: Option<PathBuf>) -> Sysroot {' '        Sysroot { explicit, default: filesearch::default_sysroot() }' '    }' '}' > rustc-$${RUSTC_VERSION}-src/compiler/rustc_session/src/config.rs\n",
            "\ttouch rustc-$${RUSTC_VERSION}-src/dl-version\n",
            "output/rustc:\n",
            "\tmkdir -p $(@D)\n",
            "\tprintf 'synthetic translated rustc\\n' > $@\n",
            "\tchmod +x $@\n",
            "output-%/rustc:\n",
            "\tmkdir -p $(@D)\n",
            "\tprintf 'synthetic translated rustc\\n' > $@\n",
            "\tchmod +x $@\n",
            "output/cargo:\n",
            "\tmkdir -p $(@D)\n",
            "\tprintf 'synthetic translated cargo\\n' > $@\n",
            "\tchmod +x $@\n",
            "output-%/cargo:\n",
            "\tmkdir -p $(@D)\n",
            "\tprintf 'synthetic translated cargo\\n' > $@\n",
            "\tchmod +x $@\n",
        )
        .as_bytes()
}

fn test_mrustc_run_rustc_makefile() -> &'static [u8] {
    b"RUSTC_ENV_VARS += LD_LIBRARY_PATH=$(abspath $(LIBDIR))\nCARGO_ENV_STAGE2_STD := CARGO_TARGET_DIR=$(OUTDIR)build-std2 RUSTC=$(abspath rustc_proxy.sh) PROXY_RUSTC=$(abspath $(BINDIR_2)rustc) PROXY_MRUSTC=$(abspath $(BINDIR_S)rustc) $(CARGO_ENV)\nCARGO_ENV_RUSTC := CARGO_TARGET_DIR=$(OUTDIR)build-rustc RUSTC=$(abspath rustc_proxy.sh) PROXY_RUSTC=$(abspath $(BINDIR_2)rustc) PROXY_MRUSTC=$(abspath $(BINDIR_S)rustc) $(CARGO_ENV)\n\nall:\n\tmkdir -p output/prefix/bin output/prefix/lib/rustlib/x86_64-unknown-linux-gnu/lib output/prefix/lib/rustlib/x86_64-unknown-linux-musl/lib\n\tprintf '%s\\n' '#!/bin/sh' 'd=$$(dirname $$0)' 'LD_LIBRARY_PATH=/old/build/prefix/lib $$d/rustc_binary \"$$@\"' > output/prefix/bin/rustc\n\tprintf '%s\\n' '#!/bin/sh' 'out=' 'prev=' 'for arg in \"$$@\"; do' '  if [ \"$$prev\" = \"-o\" ]; then out=\"$$arg\"; prev=\"\"; continue; fi' '  if [ \"$$arg\" = \"-o\" ]; then prev=\"-o\"; continue; fi' 'done' 'if [ -z \"$$out\" ]; then echo missing-output >&2; exit 2; fi' 'printf \"synthetic rlib\\\\n\" > \"$$out\"' 'echo synthetic rustc smoke' > output/prefix/bin/rustc_binary\n\tprintf 'synthetic prefix cargo\\n' > output/prefix/bin/cargo\n\tprintf 'synthetic prefix host std\\n' > output/prefix/lib/rustlib/x86_64-unknown-linux-gnu/lib/libstd.rlib\n\tprintf 'synthetic prefix musl host std\\n' > output/prefix/lib/rustlib/x86_64-unknown-linux-musl/lib/libstd.rlib\n\tchmod +x output/prefix/bin/rustc output/prefix/bin/rustc_binary output/prefix/bin/cargo\n\n$(BINDIR_S)rustc: ../output$(OUTDIR_SUF)/rustc\n\t@mkdir -p $(dir $@)\n\tcp $< $@\n$(BINDIR_2)rustc: ../output$(OUTDIR_SUF)/rustc\n\t@mkdir -p $(dir $@)\n\tcp $< $@\n$(BINDIR)rustc: $(BINDIR_2)rustc\n\t@mkdir -p $(BINDIR)\n\t$Vprintf '#!/bin/sh\\nd=$$(dirname $$0)\\nLD_LIBRARY_PATH=\"$(abspath $(OUTDIR)prefix/lib):$(abspath $(LIBDIR))\" $$d/rustc_binary \"$$@\"' >$@\n\t$Vchmod +x $@\n\n$(BINDIR)cargo: $(BINDIR)rustc\n\t$VTMPDIR=$(abspath $(PREFIX)tmp) $(CARGO_ENV_RUSTC) $(BINDIR_S)cargo build $(CARGO_FLAGS) --manifest-path $(RUST_SRC_CARGO)Cargo.toml\n\t$Vcp $(CARGO_OUTDIR_RUSTC)cargo $(BINDIR)cargo\n\noutput%/prefix-s/lib/rustlib/x86_64-unknown-linux-musl/lib/libstd.rlib:\n\tmkdir -p $(@D)\n\tprintf 'synthetic target std\\n' > $@\n"
}

fn test_rustc_driver_manifest() -> &'static [u8] {
    b"[package]\nname = \"rustc_driver\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[lib]\ncrate-type = [\"dylib\"]\n"
}

fn test_rustc_stage1_build_script() -> &'static [u8] {
    b"set -eu\ntest -f \"$MANTLE_BOOTSTRAP_PROVIDER/bin/rustc\"\ntest -f \"$MANTLE_BOOTSTRAP_PROVIDER/bin/cargo\"\nmkdir -p \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime\" \"$MANTLE_STAGE_OUTPUT/bin\" \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_HOST_TRIPLE/lib\" \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_TARGET_TRIPLE/lib\"\nrm -f \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libc.so\"\nprintf '%s\\n' '#!/bin/sh' 'exec \"$@\"' > \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libc.so\"\nchmod +x \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libc.so\"\nprintf 'synthetic shared libgcc runtime\\n' > \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libgcc_s.so.1\"\nprintf 'synthetic shared libgcc linker name\\n' > \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libgcc_s.so\"\nprintf '%s\\n' '#!/bin/sh' 'out=' 'prev=' 'for arg in \"$@\"; do' '  if [ \"$prev\" = \"-o\" ]; then out=\"$arg\"; prev=\"\"; continue; fi' '  if [ \"$arg\" = \"-o\" ]; then prev=\"-o\"; continue; fi' 'done' 'if [ -z \"$out\" ]; then echo missing-output >&2; exit 2; fi' 'printf \"synthetic rlib\\\\n\" > \"$out\"' 'echo synthetic stage1 rustc smoke' > \"$MANTLE_STAGE_OUTPUT/bin/rustc\"\nprintf 'synthetic stage1 cargo for %s\\n' \"$MANTLE_RUST_VERSION\" > \"$MANTLE_STAGE_OUTPUT/bin/cargo\"\nprintf 'synthetic stage1 host std\\n' > \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_HOST_TRIPLE/lib/libstd.rlib\"\nprintf 'synthetic stage1 target std\\n' > \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_TARGET_TRIPLE/lib/libstd.rlib\"\nchmod +x \"$MANTLE_STAGE_OUTPUT/bin/rustc\" \"$MANTLE_STAGE_OUTPUT/bin/cargo\"\n"
}

fn test_rustc_final_build_script() -> &'static [u8] {
    b"set -eu\ntest -f \"$MANTLE_BOOTSTRAP_PROVIDER/bin/rustc\"\ntest -f \"$MANTLE_BOOTSTRAP_PROVIDER/bin/cargo\"\nmkdir -p \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime\" \"$MANTLE_STAGE_OUTPUT/bin\" \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_HOST_TRIPLE/lib\" \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_TARGET_TRIPLE/lib\"\nrm -f \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libc.so\"\nprintf '%s\\n' '#!/bin/sh' 'exec \"$@\"' > \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libc.so\"\nchmod +x \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libc.so\"\nprintf 'synthetic shared libgcc runtime\\n' > \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libgcc_s.so.1\"\nprintf 'synthetic shared libgcc linker name\\n' > \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libgcc_s.so\"\nprintf '%s\\n' '#!/bin/sh' 'out=' 'prev=' 'for arg in \"$@\"; do' '  if [ \"$prev\" = \"-o\" ]; then out=\"$arg\"; prev=\"\"; continue; fi' '  if [ \"$arg\" = \"-o\" ]; then prev=\"-o\"; continue; fi' 'done' 'if [ -z \"$out\" ]; then echo missing-output >&2; exit 2; fi' 'printf \"synthetic rlib\\\\n\" > \"$out\"' 'echo synthetic final rustc smoke' > \"$MANTLE_STAGE_OUTPUT/bin/rustc\"\nprintf 'synthetic final cargo for %s\\n' \"$MANTLE_RUST_VERSION\" > \"$MANTLE_STAGE_OUTPUT/bin/cargo\"\nprintf 'synthetic final rustdoc for %s\\n' \"$MANTLE_RUST_VERSION\" > \"$MANTLE_STAGE_OUTPUT/bin/rustdoc\"\nprintf 'synthetic final host std\\n' > \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_HOST_TRIPLE/lib/libstd.rlib\"\nprintf 'synthetic final target std\\n' > \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_TARGET_TRIPLE/lib/libstd.rlib\"\nchmod +x \"$MANTLE_STAGE_OUTPUT/bin/rustc\" \"$MANTLE_STAGE_OUTPUT/bin/cargo\" \"$MANTLE_STAGE_OUTPUT/bin/rustdoc\"\n"
}

fn test_rustc_xpy_script() -> &'static [u8] {
    b"#!/bin/sh\nset -eu\nprintf '%s\\n' \"synthetic x.py for $MANTLE_RUST_VERSION $*\"\nmkdir -p \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime\" \"$MANTLE_STAGE_OUTPUT/bin\" \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_HOST_TRIPLE/lib\" \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_TARGET_TRIPLE/lib\"\nrm -f \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libc.so\"\nprintf '%s\\n' '#!/bin/sh' 'exec \"$@\"' > \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libc.so\"\nchmod +x \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libc.so\"\nprintf 'synthetic shared libgcc runtime\\n' > \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libgcc_s.so.1\"\nprintf 'synthetic shared libgcc linker name\\n' > \"$MANTLE_BUILD_DIR/rust-bootstrap-target-linker-runtime/libgcc_s.so\"\nprintf '%s\\n' '#!/bin/sh' 'out=' 'prev=' 'for arg in \"$@\"; do' '  if [ \"$prev\" = \"-o\" ]; then out=\"$arg\"; prev=\"\"; continue; fi' '  if [ \"$arg\" = \"-o\" ]; then prev=\"-o\"; continue; fi' 'done' 'if [ -z \"$out\" ]; then echo missing-output >&2; exit 2; fi' 'printf \"synthetic rlib\\\\n\" > \"$out\"' 'echo synthetic xpy rustc smoke' > \"$MANTLE_STAGE_OUTPUT/bin/rustc\"\nprintf 'synthetic xpy cargo for %s\\n' \"$MANTLE_RUST_VERSION\" > \"$MANTLE_STAGE_OUTPUT/bin/cargo\"\nprintf 'synthetic xpy rustdoc for %s\\n' \"$MANTLE_RUST_VERSION\" > \"$MANTLE_STAGE_OUTPUT/bin/rustdoc\"\nprintf 'synthetic xpy host std\\n' > \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_HOST_TRIPLE/lib/libstd.rlib\"\nprintf 'synthetic xpy target std\\n' > \"$MANTLE_STAGE_OUTPUT/lib/rustlib/$MANTLE_TARGET_TRIPLE/lib/libstd.rlib\"\nchmod +x \"$MANTLE_STAGE_OUTPUT/bin/rustc\" \"$MANTLE_STAGE_OUTPUT/bin/cargo\" \"$MANTLE_STAGE_OUTPUT/bin/rustdoc\"\n"
}

fn sha256_file_hex(path: &Path) -> String {
    sha256_hex(&fs::read(path).unwrap())
}

fn sample_sha256_hex(ch: char) -> String {
    assert!(ch.is_ascii_hexdigit(), "sample digest char must be hex");
    assert!(!ch.is_ascii_uppercase(), "sample digest char must be lowercase");
    std::iter::repeat_n(ch, SHA256_HEX_CHAR_COUNT).collect()
}

#[cfg(unix)]
fn script_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;

    fs::metadata(path).unwrap().permissions().mode() & EXECUTABLE_MODE
}

fn write_fake_provider(root: &Path) -> RustSourceProviderMetadata {
    write_bytes(root, "bin/rustc", b"rustc");
    write_bytes(root, "bin/cargo", b"cargo");
    write_bytes(root, "lib/rustlib/x86_64-unknown-linux-gnu/lib/libstd.rlib", b"host-std");
    write_bytes(root, "lib/rustlib/x86_64-unknown-linux-musl/lib/libstd.rlib", b"target-std");
    refresh_fake_receipt_and_metadata(root)
}

#[cfg(unix)]
fn write_synthetic_smoke_provider(root: &Path, sentinel_path: Option<&Path>) -> RustSourceProviderMetadata {
    write_bytes(root, "bin/rustc", synthetic_smoke_rustc_script(sentinel_path).as_bytes());
    make_executable(&root.join("bin/rustc"));
    write_bytes(root, "bin/cargo", b"cargo");
    write_bytes(root, "lib/rustlib/x86_64-unknown-linux-gnu/lib/libstd.rlib", b"host-std");
    write_bytes(root, "lib/rustlib/x86_64-unknown-linux-musl/lib/libstd.rlib", b"target-std");
    refresh_fake_receipt_and_metadata(root)
}

fn refresh_fake_receipt_and_metadata(root: &Path) -> RustSourceProviderMetadata {
    let receipt = fake_receipt(root);
    write_json(&root.join("share/mantle-rust-provider/receipts/build.json"), &receipt).unwrap();
    let metadata = fake_metadata(root);
    write_json(&root.join(RUST_SOURCE_PROVIDER_METADATA_PATH), &metadata).unwrap();
    metadata
}

#[cfg(unix)]
fn synthetic_rustc_script(sentinel_path: Option<&Path>) -> String {
    let sentinel_write =
        sentinel_path.map(|path| format!("printf launched > '{}'\n", path.display())).unwrap_or_default();
    format!(
        "#!/bin/sh\n{sentinel_write}out=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '-o' ]; then out=\"$arg\"; prev=''; continue; fi\n  if [ \"$arg\" = '-o' ]; then prev='-o'; continue; fi\ndone\nif [ -z \"$out\" ]; then echo missing-output >&2; exit 2; fi\nprintf 'synthetic rlib\\n' > \"$out\"\necho synthetic rustc smoke\n"
    )
}

#[cfg(unix)]
fn synthetic_smoke_rustc_script(sentinel_path: Option<&Path>) -> String {
    let sentinel_write =
        sentinel_path.map(|path| format!("printf launched > '{}'\n", path.display())).unwrap_or_default();
    format!(
        "#!/bin/sh\n{sentinel_write}out=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '--sysroot' ]; then echo unexpected-sysroot-value >&2; exit {SYNTHETIC_RUSTC_UNEXPECTED_SYSROOT_EXIT_CODE}; fi\n  case \"$arg\" in --sysroot|--sysroot=*) echo unexpected-sysroot >&2; exit {SYNTHETIC_RUSTC_UNEXPECTED_SYSROOT_EXIT_CODE} ;; esac\n  if [ \"$prev\" = '-o' ]; then out=\"$arg\"; prev=''; continue; fi\n  if [ \"$arg\" = '-o' ]; then prev='-o'; continue; fi\ndone\nif [ -z \"$out\" ]; then echo missing-output >&2; exit 2; fi\nprintf 'synthetic rlib\\n' > \"$out\"\necho synthetic rustc smoke\n"
    )
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(EXECUTABLE_MODE);
    fs::set_permissions(path, permissions).unwrap();
}

fn fake_receipt(root: &Path) -> RustSourceProviderBuildReceipt {
    RustSourceProviderBuildReceipt {
        schema: RUST_SOURCE_PROVIDER_RECEIPT_SCHEMA.to_string(),
        receipt_id: "build-receipt".to_string(),
        provider_id: RUST_SOURCE_PROVIDER_ID.to_string(),
        host_triple: HOST_TRIPLE.to_string(),
        target_triple: TARGET_TRIPLE.to_string(),
        source_ids: vec!["rust-src".to_string()],
        output_artifacts: vec![
            receipt_artifact(root, RustProviderRole::Rustc, "rustc", "bin/rustc"),
            receipt_artifact(root, RustProviderRole::Cargo, "cargo", "bin/cargo"),
            receipt_artifact(
                root,
                RustProviderRole::HostRustlib,
                "host-rustlib",
                "lib/rustlib/x86_64-unknown-linux-gnu/lib",
            ),
            receipt_artifact(
                root,
                RustProviderRole::TargetRustlib,
                "target-rustlib",
                "lib/rustlib/x86_64-unknown-linux-musl/lib",
            ),
        ],
        build_steps: vec![RustProviderReceiptStep {
            name: "compile-rust-from-source".to_string(),
            program: "mantle-rust-source-stage".to_string(),
            arguments: vec!["bootstrap/rust-source.ncl".to_string()],
        }],
    }
}

fn fake_metadata(root: &Path) -> RustSourceProviderMetadata {
    RustSourceProviderMetadata {
        schema: RUST_SOURCE_PROVIDER_SCHEMA.to_string(),
        provider_id: RUST_SOURCE_PROVIDER_ID.to_string(),
        host_triple: HOST_TRIPLE.to_string(),
        target_triple: TARGET_TRIPLE.to_string(),
        provenance: RustSourceProviderProvenance {
            source_built: true,
            uses_prebuilt_rust: false,
            build_recipe: "bootstrap/rust-source.ncl".to_string(),
        },
        sources: vec![RustProviderSourceIdentity {
            id: "rust-src".to_string(),
            kind: ToolchainSourceKind::Tarball,
            name: "rust-compiler-source".to_string(),
            digest_blake3: blake3::hash(b"source").to_hex().to_string(),
        }],
        build_receipts: vec![RustProviderBuildReceiptIdentity {
            id: "build-receipt".to_string(),
            kind: ToolchainBuildReceiptKind::MantleDerivation,
            name: "rust-source-build-receipt".to_string(),
            path: "share/mantle-rust-provider/receipts/build.json".to_string(),
            digest_blake3: digest_path(root, "share/mantle-rust-provider/receipts/build.json"),
        }],
        artifacts: vec![
            artifact(root, RustProviderRole::Rustc, "rustc", "bin/rustc"),
            artifact(root, RustProviderRole::Cargo, "cargo", "bin/cargo"),
            artifact(root, RustProviderRole::HostRustlib, "host-rustlib", "lib/rustlib/x86_64-unknown-linux-gnu/lib"),
            artifact(
                root,
                RustProviderRole::TargetRustlib,
                "target-rustlib",
                "lib/rustlib/x86_64-unknown-linux-musl/lib",
            ),
            artifact(
                root,
                RustProviderRole::ProviderReceipt,
                "build-receipt",
                "share/mantle-rust-provider/receipts/build.json",
            ),
        ],
    }
}

fn artifact(root: &Path, role: RustProviderRole, name: &str, path: &str) -> RustProviderArtifact {
    RustProviderArtifact {
        role,
        name: name.to_string(),
        path: path.to_string(),
        content_digest_blake3: digest_path(root, path),
        source_id: "rust-src".to_string(),
        build_receipt_id: "build-receipt".to_string(),
    }
}

fn receipt_artifact(root: &Path, role: RustProviderRole, name: &str, path: &str) -> RustProviderReceiptArtifact {
    RustProviderReceiptArtifact {
        role,
        name: name.to_string(),
        path: path.to_string(),
        content_digest_blake3: digest_path(root, path),
    }
}

fn write_bytes(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn digest_path(root: &Path, relative: &str) -> String {
    content_digest_blake3(&root.join(relative)).unwrap()
}

fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), RustSourceProviderError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| RustSourceProviderError::Parse(format!("serialize test metadata: {err}")))?;
    let parent = path
        .parent()
        .ok_or_else(|| RustSourceProviderError::Read(format!("{} has no parent", path.display())))?;
    fs::create_dir_all(parent)
        .map_err(|err| RustSourceProviderError::Read(format!("create {}: {err}", parent.display())))?;
    fs::write(path, bytes).map_err(|err| RustSourceProviderError::Read(format!("write {}: {err}", path.display())))
}
