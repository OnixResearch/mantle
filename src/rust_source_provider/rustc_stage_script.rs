#![forbid(unsafe_code)]

//! Pure script and boundary-manifest generation for rustc stage1 and final bootstrap stages.

use super::*;

pub(super) fn rustc_stage_boundary_manifest(
    boundary: &RustSourceProviderRustcStageBoundary,
    patch_plan: &RustBootstrapPatchPlan,
    schema: &str,
    candidate_only: bool,
) -> serde_json::Value {
    let mut manifest = serde_json::json!({
        "schema": schema,
        "full_source_execution": full_source_context_manifest(boundary.full_source_context.as_ref()),
        "route_plan": {
            "path": boundary.route_plan_path.display().to_string(),
            "digest_blake3": &boundary.route_plan_digest_blake3,
            "policy_digest_blake3": &boundary.route_policy_digest_blake3,
        },
        "stage": {
            "id": &boundary.stage_id,
            "kind": boundary.stage_kind,
            "bootstrap_stage_id": &boundary.bootstrap_stage_id,
            "rust_version": &boundary.rust_version,
            "host_triple": &boundary.host_triple,
            "target_triple": &boundary.target_triple,
            "source_ids": &boundary.source_ids,
            "expected_outputs": &boundary.expected_outputs,
        },
        "bootstrap_provider_candidate": {
            "path": boundary.bootstrap_provider_candidate_dir.display().to_string(),
            "metadata_digest_blake3": &boundary.bootstrap_provider_metadata_digest_blake3,
            "policy_digest_blake3": &boundary.bootstrap_provider_policy_digest_blake3,
        },
        "patch_plan": patch_plan,
        "sources": &boundary.sources,
        "paths": {
            "archive_dir": boundary.archive_dir.display().to_string(),
            "source_dir": boundary.source_dir.display().to_string(),
            "build_dir": boundary.build_dir.display().to_string(),
            "stage_output_dir": boundary.stage_output_dir.display().to_string(),
            "output_dir": boundary.output_dir.display().to_string(),
            "script": boundary.script_path.display().to_string(),
            "source_manifest": boundary.sources_manifest_path.display().to_string(),
            "build_manifest": boundary.build_manifest_path.display().to_string(),
            "build_log": boundary.build_log_path.display().to_string(),
        },
        "next_blocked_reason": RUST_SOURCE_PROVIDER_BLOCKED_REASON,
    });
    if candidate_only && let Some(map) = manifest.as_object_mut() {
        map.insert("candidate_only".to_string(), serde_json::Value::Bool(true));
    }
    manifest
}

pub(super) struct RustcStageScriptSpec<'a> {
    stage_label: &'a str,
    shell_program: &'a str,
    source_build_script: &'a str,
    generated_script: &'a str,
    goals: &'a str,
    bootstrap_tools_json: &'a str,
    require_rustdoc: bool,
}

pub(super) fn build_rustc_stage_boundary_script(
    boundary: &RustSourceProviderRustcStageBoundary,
    stage: &RustcStageScriptSpec<'_>,
    patch_plan: &RustBootstrapPatchPlan,
) -> Result<String, RustSourceProviderError> {
    let inputs = rustc_stage_script_inputs(
        stage.stage_label,
        &boundary.stage_id,
        &boundary.source_dir,
        &boundary.sources,
        stage.source_build_script,
    )?;
    let full_source_context = boundary.full_source_context.as_ref();
    let mut script = String::new();
    push_generated_script_shebang(&mut script, full_source_context)?;
    push_rustc_stage_script_header(&mut script, boundary, stage.shell_program, &inputs);
    if let Some(context) = full_source_context {
        push_full_source_tool_bindings(&mut script, context)?;
    }
    push_generated_scratch_temp_environment(&mut script);
    push_rustc_stage_script_input_checks(
        &mut script,
        stage.stage_label,
        stage.generated_script,
        patch_plan,
        full_source_context,
    )?;
    push_rustc_stage_script_build_commands(
        &mut script,
        stage.stage_label,
        stage.goals,
        stage.bootstrap_tools_json,
        stage.require_rustdoc,
    );
    Ok(script)
}

pub(super) fn write_rustc_stage1_boundary(
    boundary: &RustSourceProviderRustcStage1Boundary,
) -> Result<blake3::Hash, RustSourceProviderError> {
    let patch_plan = rustc_stage1_patch_plan(boundary)?;
    let manifest = rustc_stage_boundary_manifest(boundary, &patch_plan, RUSTC_STAGE1_PLAN_SCHEMA, false);
    let script = rustc_stage1_boundary_script(boundary)?;
    write_rustc_stage_boundary_files(boundary, "rustc stage1", &manifest, &script)
}

pub(super) fn rustc_stage1_boundary_script(
    boundary: &RustSourceProviderRustcStage1Boundary,
) -> Result<String, RustSourceProviderError> {
    let patch_plan = rustc_stage1_patch_plan(boundary)?;
    build_rustc_stage_boundary_script(
        boundary,
        &RustcStageScriptSpec {
            stage_label: "rustc stage1",
            shell_program: RUSTC_STAGE1_SHELL_PROGRAM,
            source_build_script: RUSTC_STAGE1_SOURCE_BUILD_SCRIPT,
            generated_script: RUSTC_STAGE1_GENERATED_BUILD_SCRIPT,
            goals: RUSTC_STAGE1_XPY_GOALS,
            bootstrap_tools_json: RUSTC_STAGE1_BOOTSTRAP_TOOLS_JSON,
            require_rustdoc: false,
        },
        &patch_plan,
    )
}

pub(super) fn write_rustc_final_boundary(
    boundary: &RustSourceProviderRustcFinalBoundary,
) -> Result<blake3::Hash, RustSourceProviderError> {
    let patch_plan = rustc_final_patch_plan(boundary)?;
    let manifest = rustc_stage_boundary_manifest(boundary, &patch_plan, RUSTC_FINAL_PLAN_SCHEMA, true);
    let script = rustc_final_boundary_script(boundary)?;
    write_rustc_stage_boundary_files(boundary, "rustc final", &manifest, &script)
}

pub(super) fn rustc_final_boundary_script(
    boundary: &RustSourceProviderRustcFinalBoundary,
) -> Result<String, RustSourceProviderError> {
    let patch_plan = rustc_final_patch_plan(boundary)?;
    build_rustc_stage_boundary_script(
        boundary,
        &RustcStageScriptSpec {
            stage_label: "rustc final",
            shell_program: RUSTC_FINAL_SHELL_PROGRAM,
            source_build_script: RUSTC_FINAL_SOURCE_BUILD_SCRIPT,
            generated_script: RUSTC_FINAL_GENERATED_BUILD_SCRIPT,
            goals: RUSTC_FINAL_XPY_GOALS,
            bootstrap_tools_json: RUSTC_FINAL_BOOTSTRAP_TOOLS_JSON,
            require_rustdoc: true,
        },
        &patch_plan,
    )
}

pub(super) struct RustcStageScriptInputs {
    source_id: String,
    source_path: PathBuf,
    build_script_path: PathBuf,
}

pub(super) fn rustc_stage_build_source<'a>(
    stage_label: &str,
    stage_id: &str,
    sources: &'a [RustSourceProviderBootstrapSource],
) -> Result<&'a RustSourceProviderBootstrapSource, RustSourceProviderError> {
    let mut matches = sources.iter().filter(|source| source.id.starts_with(FIRST_STAGE_RUST_SOURCE_PREFIX));
    let Some(source) = matches.next() else {
        return Err(RustSourceProviderError::Build(format!("{stage_label} '{stage_id}' has no Rust source")));
    };
    if matches.next().is_none() {
        return Ok(source);
    }
    Err(RustSourceProviderError::Build(format!("{stage_label} '{stage_id}' has multiple Rust sources")))
}

pub(super) fn rustc_stage_script_inputs(
    stage_label: &str,
    stage_id: &str,
    source_dir: &Path,
    sources: &[RustSourceProviderBootstrapSource],
    build_script_name: &str,
) -> Result<RustcStageScriptInputs, RustSourceProviderError> {
    let source = rustc_stage_build_source(stage_label, stage_id, sources)?;
    let source_component = safe_source_component(&source.id)?;
    let source_path = source_dir.join(&source_component);
    let build_script_path = source_path.join(build_script_name);
    Ok(RustcStageScriptInputs {
        source_id: source.id.clone(),
        source_path,
        build_script_path,
    })
}

pub(super) fn push_rustc_stage_script_header(
    script: &mut String,
    boundary: &RustSourceProviderRustcStageBoundary,
    shell_program: &str,
    inputs: &RustcStageScriptInputs,
) {
    let stage_id = shell_quote(&boundary.stage_id);
    let rust_version = shell_quote(&boundary.rust_version);
    let host_triple = shell_quote(&boundary.host_triple);
    let target_triple = shell_quote(&boundary.target_triple);
    let sources_manifest = shell_quote(&boundary.sources_manifest_path.display().to_string());
    let source_id = shell_quote(&inputs.source_id);
    let source_path = shell_quote(&inputs.source_path.display().to_string());
    let build_script = shell_quote(&inputs.build_script_path.display().to_string());
    let bootstrap_provider = shell_quote(&boundary.bootstrap_provider_candidate_dir.display().to_string());
    let build_dir = shell_quote(&boundary.build_dir.display().to_string());
    let stage_output = shell_quote(&boundary.stage_output_dir.display().to_string());
    let shell_program = shell_quote(shell_program);
    push_fmt(
        script,
        format_args!(
            r#"set -eu
STAGE_ID={stage_id}
RUSTC_VERSION={rust_version}
HOST_TRIPLE={host_triple}
TARGET_TRIPLE={target_triple}
SOURCE_MANIFEST={sources_manifest}
RUST_SOURCE_ID={source_id}
RUST_SOURCE={source_path}
BUILD_SCRIPT={build_script}
BOOTSTRAP_PROVIDER={bootstrap_provider}
BUILD_DIR={build_dir}
STAGE_OUTPUT={stage_output}
SHELL_PROGRAM={shell_program}
"#
        ),
    );
}

pub(super) fn push_rustc_stage_script_input_checks(
    script: &mut String,
    stage_label: &str,
    generated_script: &str,
    patch_plan: &RustBootstrapPatchPlan,
    full_source_context: Option<&FullSourceRustExecutionContext>,
) -> Result<(), RustSourceProviderError> {
    push_fmt(script, format_args!("printf '%s\\n' \"mantle {stage_label}: $STAGE_ID\"\n"));
    let missing_manifest = format!("missing {stage_label} source manifest");
    let missing_source = format!("missing verified {stage_label} source");
    let missing_script = format!("{stage_label} source has no build script or x.py");
    push_required_shell_var_file_check(
        script,
        "SOURCE_MANIFEST",
        missing_manifest.as_str(),
        FIRST_STAGE_MISSING_SOURCE_EXIT_CODE,
    );
    push_required_shell_var_dir_check(
        script,
        "RUST_SOURCE",
        missing_source.as_str(),
        FIRST_STAGE_MISSING_SOURCE_EXIT_CODE,
    );
    push_rustc_source_build_script_resolution(
        script,
        missing_script.as_str(),
        generated_script,
        patch_plan,
        full_source_context,
    )?;
    push_required_shell_path_file_check(
        script,
        "\"$BOOTSTRAP_PROVIDER/bin/rustc\"",
        "bootstrap provider candidate has no rustc",
        RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
    );
    push_required_shell_path_file_check(
        script,
        "\"$BOOTSTRAP_PROVIDER/bin/cargo\"",
        "bootstrap provider candidate has no cargo",
        RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
    );
    push_required_shell_path_dir_check(
        script,
        "\"$BOOTSTRAP_PROVIDER/lib/rustlib/$TARGET_TRIPLE/lib\"",
        "bootstrap provider candidate has no target rustlib",
        RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
    );
    if full_source_context.is_some() {
        let msg = format!("receipt-bound shell is required for {stage_label}");
        push_required_shell_path_file_check(
            script,
            "\"$SHELL_PROGRAM\"",
            msg.as_str(),
            RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
        );
    } else {
        let msg = format!("sh is required for {stage_label}");
        push_required_shell_command_check(script, "SHELL_PROGRAM", msg.as_str());
    }
    Ok(())
}

pub(super) struct MissingBuildScriptMessage<'a>(&'a str);

impl<'a> From<&'a str> for MissingBuildScriptMessage<'a> {
    fn from(value: &'a str) -> Self {
        Self(value)
    }
}

pub(super) struct GeneratedBuildScriptFile<'a>(&'a str);

impl<'a> From<&'a str> for GeneratedBuildScriptFile<'a> {
    fn from(value: &'a str) -> Self {
        Self(value)
    }
}

pub(super) fn push_rustc_source_build_script_resolution<'a>(
    script: &mut String,
    missing_message: impl Into<MissingBuildScriptMessage<'a>>,
    generated_script_file: impl Into<GeneratedBuildScriptFile<'a>>,
    patch_plan: &RustBootstrapPatchPlan,
    full_source_context: Option<&FullSourceRustExecutionContext>,
) -> Result<(), RustSourceProviderError> {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    let missing_message = missing_message.into().0;
    let generated_script_file = generated_script_file.into().0;
    script.push_str("if [ -f \"$BUILD_SCRIPT\" ]; then\n");
    script.push_str("  RESOLVED_BUILD_SCRIPT=\"$BUILD_SCRIPT\"\n");
    script.push_str("else\n");
    script.push_str("  XPY_SCRIPT=\"$RUST_SOURCE/");
    script.push_str(RUSTC_SOURCE_XPY_SCRIPT);
    script.push_str("\"\n");
    script.push_str("  if [ ! -f \"$XPY_SCRIPT\" ]; then printf '%s\\n' ");
    script.push_str(&shell_quote(missing_message));
    script.push_str(" >&2; exit ");
    script.push_str(&RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE.to_string());
    script.push_str("; fi\n");
    script.push_str("  mkdir -p \"$BUILD_DIR\"\n");
    script.push_str("  RESOLVED_BUILD_SCRIPT=\"$BUILD_DIR/");
    script.push_str(generated_script_file);
    script.push_str("\"\n");
    push_generated_rustc_source_build_script(script, patch_plan, full_source_context)?;
    script.push_str("  chmod +x \"$RESOLVED_BUILD_SCRIPT\"\n");
    script.push_str("fi\n");
    Ok(())
}

pub(super) fn push_generated_rustc_source_build_script(
    script: &mut String,
    patch_plan: &RustBootstrapPatchPlan,
    full_source_context: Option<&FullSourceRustExecutionContext>,
) -> Result<(), RustSourceProviderError> {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str("  cat > \"$RESOLVED_BUILD_SCRIPT\" <<'MANTLE_RUST_SOURCE_GENERATED_SCRIPT'\n");
    push_generated_script_shebang(script, full_source_context)?;
    script.push_str("set -eu\n");
    script.push_str("CONFIG=\"$MANTLE_BUILD_DIR/");
    script.push_str(RUSTC_SOURCE_GENERATED_CONFIG_FILE);
    script.push_str("\"\n");
    script.push_str("mkdir -p \"$MANTLE_BUILD_DIR\" \"$MANTLE_STAGE_OUTPUT\"\n");
    push_rustc_source_build_env_scrub(script);
    push_rustc_source_build_tool_discovery(script, full_source_context)?;
    push_generated_rustc_source_build_config(script, full_source_context);
    push_rustc_source_patch_plan_operations(script, patch_plan)?;
    push_generated_rustc_source_xpy_invocation(script, full_source_context.is_some());
    script.push_str("MANTLE_RUST_SOURCE_GENERATED_SCRIPT\n");
    Ok(())
}

fn push_generated_rustc_source_build_config(
    script: &mut String,
    full_source_context: Option<&FullSourceRustExecutionContext>,
) {
    script.push_str(concat!(
        "MANTLE_RUST_TOOLS=${MANTLE_RUST_BOOTSTRAP_TOOLS:-'[\"cargo\"]'}\n",
        "case \" $MANTLE_RUST_BUILD_GOALS \" in *' rustdoc '*) MANTLE_RUST_TOOLS='[\"cargo\", \"rustdoc\"]' ;; esac\n",
        "MANTLE_RUST_GNU_HOST_LLD_CONFIG=\n",
        "if [ \"$MANTLE_HOST_TRIPLE\" = \"x86_64-unknown-linux-gnu\" ]; then\n",
        "  MANTLE_RUST_GNU_HOST_LLD_CONFIG='lld = false\nuse-lld = false'\n",
        "fi\n",
        "cat > \"$CONFIG\" <<MANTLE_RUST_BUILD_CONFIG\n",
        "profile = \"compiler\"\n",
        "change-id = \"ignore\"\n\n",
        "[build]\n",
        "build = \"$MANTLE_HOST_TRIPLE\"\n",
        "host = [\"$MANTLE_HOST_TRIPLE\"]\n",
        "target = [\"$MANTLE_HOST_TRIPLE\", \"$MANTLE_TARGET_TRIPLE\"]\n",
    ));
    script.push_str(&format!("jobs = {RUST_BOOTSTRAP_JOB_COUNT}\n"));
    script.push_str(concat!(
        "cargo = \"$MANTLE_BOOTSTRAP_PROVIDER/bin/cargo\"\n",
        "rustc = \"$MANTLE_BOOTSTRAP_PROVIDER/bin/rustc\"\n",
        "extended = true\n",
        "tools = $MANTLE_RUST_TOOLS\n",
        "vendor = true\n",
        "cargo-native-static = true\n",
        "build-dir = \"$MANTLE_BUILD_DIR/rust-build\"\n\n",
        "[install]\n",
        "prefix = \"$MANTLE_STAGE_OUTPUT\"\n",
        "sysconfdir = \"etc\"\n\n",
        "[rust]\n",
        "download-rustc = false\n",
        "channel = \"stable\"\n",
        "codegen-tests = false\n",
        "deny-warnings = false\n\n",
        "$MANTLE_RUST_GNU_HOST_LLD_CONFIG\n",
        "[llvm]\n",
    ));
    push_rustc_source_llvm_config(script, full_source_context);
    script.push_str("MANTLE_RUST_BUILD_CONFIG\n");
}

fn push_generated_rustc_source_xpy_invocation(script: &mut String, is_full_source_bound: bool) {
    script.push_str("printf '%s\\n' \"using generated x.py Rust build adapter: $MANTLE_RUST_SOURCE\"\n");
    if is_full_source_bound {
        push_fmt(
            script,
            format_args!(
                concat!(
                    "if [ ! -x \"$MANTLE_PYTHON_PROGRAM\" ]; then printf '%s\\n' 'receipt-bound Python is unavailable' >&2; exit {exit}; fi\n",
                    "\"$MANTLE_PYTHON_PROGRAM\" \"$MANTLE_RUST_SOURCE/{xpy}\" --config \"$CONFIG\" $MANTLE_RUST_BUILD_GOALS\n",
                ),
                exit = RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
                xpy = RUSTC_SOURCE_XPY_SCRIPT,
            ),
        );
    } else {
        push_fmt(
            script,
            format_args!(
                concat!(
                    "if [ -x \"$MANTLE_RUST_SOURCE/{xpy}\" ]; then\n",
                    "  \"$MANTLE_RUST_SOURCE/{xpy}\" --config \"$CONFIG\" $MANTLE_RUST_BUILD_GOALS\n",
                    "elif command -v python3 >/dev/null 2>&1; then\n",
                    "  python3 \"$MANTLE_RUST_SOURCE/{xpy}\" --config \"$CONFIG\" $MANTLE_RUST_BUILD_GOALS\n",
                    "else\n",
                    "  printf '%s\\n' 'x.py is not executable and python3 is unavailable' >&2\n",
                    "  exit {exit}\n",
                    "fi\n",
                ),
                xpy = RUSTC_SOURCE_XPY_SCRIPT,
                exit = RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
            ),
        );
    }
}

pub(super) fn push_rustc_source_llvm_config(
    script: &mut String,
    full_source_context: Option<&FullSourceRustExecutionContext>,
) {
    debug_assert!(!script.contains('\0'));
    script.push_str("download-ci-llvm = false\n");
    script.push_str("ninja = false\n");
    if full_source_context.is_some() {
        script.push_str("cflags = \"$MANTLE_LINUX_HEADERS_CFLAGS\"\n");
        script.push_str("cxxflags = \"$MANTLE_LINUX_HEADERS_CFLAGS\"\n");
    }
    script.push_str(RUSTC_SOURCE_LLVM_BUILD_CONFIG);
    assert!(script.contains("download-ci-llvm = false"));
    assert!(script.contains(RUSTC_SOURCE_LLVM_BUILD_CONFIG.trim_end()));
}

pub(super) fn push_rustc_source_patch_plan_operations(
    script: &mut String,
    patch_plan: &RustBootstrapPatchPlan,
) -> Result<(), RustSourceProviderError> {
    for operation in patch_plan
        .operations
        .iter()
        .filter(|operation| operation.phase == RustBootstrapPatchPhase::RustBootstrapBeforeXpy)
    {
        push_rustc_source_patch_plan_operation(script, operation)?;
    }
    Ok(())
}

pub(super) fn push_rustc_source_patch_plan_operation(
    script: &mut String,
    operation: &RustBootstrapPatchOperation,
) -> Result<(), RustSourceProviderError> {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    match operation.kind {
        RustBootstrapPatchOperationKind::RustBootstrapTargetToolConfig => {
            push_rustc_source_build_target_tool_config(script);
        }
        RustBootstrapPatchOperationKind::RustBootstrapWorkspaceIsolation => {
            push_rustc_source_bootstrap_workspace_isolation(script);
        }
        RustBootstrapPatchOperationKind::RustBootstrapRustcDriverRlib => {
            push_rustc_source_musl_rustc_driver_rlib_patch(script);
        }
        RustBootstrapPatchOperationKind::RustBootstrapSysrootFallback => {
            push_rustc_source_musl_sysroot_env_fallback_patch(script);
        }
        RustBootstrapPatchOperationKind::RustBootstrapRustcPrivateToolRlibLookup => {
            push_rustc_source_musl_rustc_private_tool_sysroot_patch(script);
        }
        RustBootstrapPatchOperationKind::ProviderContractAssertion => {}
        unsupported => {
            return Err(RustSourceProviderError::Validate(format!(
                "unsupported Rust bootstrap script patch operation {unsupported:?}"
            )));
        }
    }
    Ok(())
}

pub(super) struct MuslRustcDriverRlibPatchSpec<'a> {
    pub(super) host_var: &'a str,
    pub(super) indent: &'a str,
    pub(super) label_prefix: &'a str,
    pub(super) manifest_expr: &'a str,
    pub(super) tmp_expr: &'a str,
    pub(super) exit_code: i32,
    pub(super) commit_cmd: &'a str,
}

pub(super) fn push_musl_rustc_driver_rlib_patch(script: &mut String, spec: &MuslRustcDriverRlibPatchSpec<'_>) {
    let i = spec.indent;
    push_fmt(
        script,
        format_args!(
            concat!(
                "if [ \"${host_var}\" = \"{triple}\" ]; then\n",
                "{i}printf '%s\\n' 'normalizing {label}rustc_driver crate type for static musl compiler host'\n",
                "{i}rustc_driver_manifest={manifest}\n",
                "{i}if [ ! -f \"$rustc_driver_manifest\" ]; then printf '%s\\n' '{label}rustc_driver manifest missing before musl host normalization' >&2; exit {exit}; fi\n",
                "{i}rustc_driver_manifest_tmp={tmp}\n",
                "{i}rustc_driver_replaced=false\n",
                "{i}rustc_driver_seen_rlib=false\n",
                "{i}: > \"$rustc_driver_manifest_tmp\"\n",
                "{i}while IFS= read -r line || [ -n \"$line\" ]; do\n",
                "{i}  case \"$line\" in\n",
                "{i}    {dylib}) printf '%s\\n' {rlib} >> \"$rustc_driver_manifest_tmp\"; rustc_driver_replaced=true ;;\n",
                "{i}    {rlib}) printf '%s\\n' \"$line\" >> \"$rustc_driver_manifest_tmp\"; rustc_driver_seen_rlib=true ;;\n",
                "{i}    *) printf '%s\\n' \"$line\" >> \"$rustc_driver_manifest_tmp\" ;;\n",
                "{i}  esac\n",
                "{i}done < \"$rustc_driver_manifest\"\n",
                "{i}if [ \"$rustc_driver_replaced\" = false ] && [ \"$rustc_driver_seen_rlib\" = false ]; then printf '%s\\n' '{label}rustc_driver manifest lacks expected crate-type line for musl host normalization' >&2; exit {exit}; fi\n",
                "{commit}",
                "fi\n",
            ),
            host_var = spec.host_var,
            triple = FIRST_STAGE_MUSL_TRIPLE,
            i = i,
            label = spec.label_prefix,
            manifest = spec.manifest_expr,
            exit = spec.exit_code,
            tmp = spec.tmp_expr,
            dylib = shell_quote(FIRST_STAGE_RUSTC_DRIVER_DYLIB_CRATE_TYPE_LINE),
            rlib = shell_quote(FIRST_STAGE_RUSTC_DRIVER_RLIB_CRATE_TYPE_LINE),
            commit = spec.commit_cmd,
        ),
    );
}

pub(super) fn push_rustc_source_musl_rustc_driver_rlib_patch(script: &mut String) {
    let manifest_expr = format!("\"$MANTLE_RUST_SOURCE/{RUSTC_SOURCE_RUSTC_DRIVER_MANIFEST}\"");
    push_musl_rustc_driver_rlib_patch(script, &MuslRustcDriverRlibPatchSpec {
        host_var: "MANTLE_HOST_TRIPLE",
        indent: "  ",
        label_prefix: "Rust bootstrap ",
        manifest_expr: &manifest_expr,
        tmp_expr: "\"$MANTLE_BUILD_DIR/rust-bootstrap-rustc-driver-Cargo.toml\"",
        exit_code: RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
        commit_cmd: "  mv \"$rustc_driver_manifest_tmp\" \"$rustc_driver_manifest\"\n",
    });
}

pub(super) fn push_rustc_source_musl_sysroot_env_fallback_patch(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str(&format!("if [ \"$MANTLE_HOST_TRIPLE\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ]; then\n"));
    script.push_str("  printf '%s\\n' 'normalizing Rust bootstrap sysroot fallback for static musl compiler host'\n");
    script.push_str("  filesearch_source=\"$MANTLE_RUST_SOURCE/");
    script.push_str(RUSTC_SOURCE_FILESEARCH_SOURCE);
    script.push_str("\"\n");
    script.push_str(&format!(
        "  if [ ! -f \"$filesearch_source\" ]; then printf '%s\\n' 'Rust bootstrap filesearch source missing before musl sysroot normalization' >&2; exit {RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("  filesearch_tmp=\"$MANTLE_BUILD_DIR/rust-bootstrap-filesearch.rs\"\n");
    script.push_str("  filesearch_replaced=false\n");
    script.push_str("  filesearch_seen_env_fallback=false\n");
    script.push_str("  filesearch_after_from_env=false\n");
    script.push_str("  : > \"$filesearch_tmp\"\n");
    script.push_str("  while IFS= read -r line || [ -n \"$line\" ]; do\n");
    script.push_str("    if [ \"$filesearch_after_from_env\" = true ]; then\n");
    script.push_str("      case \"$line\" in\n");
    script.push_str(&format!(
        "        {dylib_fallback}) printf '%s\\n' {env_fallback} {dylib_fallback} >> \"$filesearch_tmp\"; filesearch_replaced=true; filesearch_after_from_env=false; continue ;;\n",
        dylib_fallback = shell_quote(RUSTC_SOURCE_FILESEARCH_DYLIB_FALLBACK_LINE),
        env_fallback = shell_quote(RUSTC_SOURCE_FILESEARCH_ENV_FALLBACK_LINE),
    ));
    script.push_str(&format!(
        "        {env_fallback}) printf '%s\\n' \"$line\" >> \"$filesearch_tmp\"; filesearch_seen_env_fallback=true; filesearch_after_from_env=false; continue ;;\n",
        env_fallback = shell_quote(RUSTC_SOURCE_FILESEARCH_ENV_FALLBACK_LINE),
    ));
    script.push_str("      esac\n");
    script.push_str("      filesearch_after_from_env=false\n");
    script.push_str("    fi\n");
    script.push_str("    case \"$line\" in\n");
    script.push_str(&format!(
        "      {from_env}) printf '%s\\n' \"$line\" >> \"$filesearch_tmp\"; filesearch_after_from_env=true; continue ;;\n",
        from_env = shell_quote(RUSTC_SOURCE_FILESEARCH_DEFAULT_SYSROOT_LINE),
    ));
    script.push_str(&format!(
        "      {env_fallback}) filesearch_seen_env_fallback=true ;;\n",
        env_fallback = shell_quote(RUSTC_SOURCE_FILESEARCH_ENV_FALLBACK_LINE),
    ));
    script.push_str("    esac\n");
    script.push_str("    printf '%s\\n' \"$line\" >> \"$filesearch_tmp\"\n");
    script.push_str("  done < \"$filesearch_source\"\n");
    script.push_str(&format!(
        "  if [ \"$filesearch_replaced\" = false ] && [ \"$filesearch_seen_env_fallback\" = false ]; then printf '%s\\n' 'Rust bootstrap filesearch source lacks expected sysroot fallback lines for musl host normalization' >&2; exit {RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("  mv \"$filesearch_tmp\" \"$filesearch_source\"\n");
    script.push_str("fi\n");
}

pub(super) fn push_rustc_source_musl_rustc_private_tool_sysroot_patch(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str(&format!("if [ \"$MANTLE_HOST_TRIPLE\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ]; then\n"));
    script.push_str("  printf '%s\\n' ");
    script.push_str(&shell_quote(RUSTC_SOURCE_TOOL_BUILD_RLIB_SYSROOT_MARKER));
    script.push('\n');
    script.push_str("  tool_build_source=\"$MANTLE_RUST_SOURCE/");
    script.push_str(RUSTC_SOURCE_TOOL_BUILD_SOURCE);
    script.push_str("\"\n");
    script.push_str(&format!(
        "  if [ ! -f \"$tool_build_source\" ]; then printf '%s\\n' 'Rust bootstrap tool source missing before rustc-private rlib lookup normalization' >&2; exit {RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("  tool_build_tmp=\"$MANTLE_BUILD_DIR/rust-bootstrap-tool.rs\"\n");
    script.push_str("  tool_build_after_cargo_anchor=false\n");
    script.push_str("  tool_build_inserted=false\n");
    script.push_str("  : > \"$tool_build_tmp\"\n");
    script.push_str("  while IFS= read -r line || [ -n \"$line\" ]; do\n");
    script.push_str("    printf '%s\\n' \"$line\" >> \"$tool_build_tmp\"\n");
    script.push_str("    if [ \"$tool_build_after_cargo_anchor\" = true ]; then\n");
    script.push_str("      case \"$line\" in\n");
    script
        .push_str(&format!("        {cargo_end})\n", cargo_end = shell_quote(RUSTC_SOURCE_TOOL_BUILD_CARGO_END_LINE),));
    script.push_str("          printf '%s\\n' \\\n");
    script.push_str("'        if self.mode == Mode::ToolRustcPrivate {' \\\n");
    script.push_str("'            cargo.append_to_env(' \\\n");
    script.push_str("'                \"RUSTC_ADDITIONAL_SYSROOT_PATHS\",' \\\n");
    script.push_str("'                builder' \\\n");
    script.push_str("'                    .cargo_out(self.build_compiler, Mode::Rustc, target)' \\\n");
    script.push_str("'                    .join(\"deps\")' \\\n");
    script.push_str("'                    .to_str()' \\\n");
    script.push_str("'                    .expect(\"rustc private tool rlib path should be UTF-8\")' \\\n");
    script.push_str("'                    .to_owned(),' \\\n");
    script.push_str("'                \",\",' \\\n");
    script.push_str("'            );' \\\n");
    script.push_str("'        }' >> \"$tool_build_tmp\"\n");
    script.push_str("          tool_build_inserted=true\n");
    script.push_str("          tool_build_after_cargo_anchor=false\n");
    script.push_str("          continue\n");
    script.push_str("          ;;\n");
    script.push_str("      esac\n");
    script.push_str("    fi\n");
    script.push_str("    case \"$line\" in\n");
    script.push_str(&format!(
        "      {cargo_anchor}) tool_build_after_cargo_anchor=true ;;\n",
        cargo_anchor = shell_quote(RUSTC_SOURCE_TOOL_BUILD_CARGO_ANCHOR_LINE),
    ));
    script.push_str("    esac\n");
    script.push_str("  done < \"$tool_build_source\"\n");
    script.push_str(&format!(
        "  if [ \"$tool_build_inserted\" = false ]; then printf '%s\\n' {error} >&2; exit {RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE}; fi\n",
        error = shell_quote(RUSTC_SOURCE_TOOL_BUILD_RLIB_SYSROOT_ERROR),
    ));
    script.push_str("  mv \"$tool_build_tmp\" \"$tool_build_source\"\n");
    script.push_str("fi\n");
}

pub(super) fn push_rustc_source_build_env_scrub(script: &mut String) {
    script.push_str("printf '%s\\n' 'scrubbing inherited Rust bootstrap Cargo environment'\n");
    for var_name in FIRST_STAGE_ENV_SCRUB_VARS {
        script.push_str(&format!("unset {var_name}\n"));
    }
    script.push_str("CARGO_HOME=\"$MANTLE_BUILD_DIR/");
    script.push_str(RUSTC_SOURCE_GENERATED_CARGO_HOME_DIR);
    script.push_str("\"\n");
    script.push_str("mkdir -p \"$CARGO_HOME\"\n");
    script.push_str("export CARGO_HOME\n");
    script.push_str("RUSTC_WRAPPER=\n");
    script.push_str("RUSTC_WORKSPACE_WRAPPER=\n");
    script.push_str("export RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER\n");
}

pub(super) fn push_fmt(script: &mut String, args: std::fmt::Arguments<'_>) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    if let Some(literal) = args.as_str() {
        script.push_str(literal);
    } else {
        script.push_str(&std::fmt::format(args));
    }
}

pub(super) struct TargetToolchainRootPreferenceSpec<'a> {
    pub(super) root_var: &'a str,
    pub(super) cc_var: &'a str,
    pub(super) candidates_expr: &'a str,
    pub(super) exit_code: i32,
    pub(super) log_label: &'a str,
}

pub(super) fn push_target_toolchain_root_preference(script: &mut String, spec: &TargetToolchainRootPreferenceSpec<'_>) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "{root}=${{{root_env}:-${{{source_root}:-}}}}\n",
                "if [ -n \"${root}\" ]; then\n",
                "  {cc}=\n",
                "  for candidate_name in {candidates}; do\n",
                "    if [ -x \"${root}/bin/$candidate_name\" ]; then {cc}=\"${root}/bin/$candidate_name\"; break; fi\n",
                "  done\n",
                "  if [ -z \"${cc}\" ]; then printf '%s\\n' {missing} >&2; exit {exit}; fi\n",
                "  printf '%s\\n' \"using explicit {label}source-root musl target toolchain: ${root}\"\n",
                "fi\n",
            ),
            root = spec.root_var,
            root_env = FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_VAR,
            source_root = FIRST_STAGE_SOURCE_ROOT_VAR,
            cc = spec.cc_var,
            candidates = spec.candidates_expr,
            missing = shell_quote(FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_GCC_MISSING),
            exit = spec.exit_code,
            label = spec.log_label,
        ),
    );
}

pub(super) struct TargetToolchainRootValidationSpec<'a> {
    pub(super) indent: &'a str,
    pub(super) root_var: &'a str,
    pub(super) required_tools: &'a str,
    pub(super) sysroot_var: &'a str,
    pub(super) exit_code: i32,
}

pub(super) fn push_target_toolchain_root_validation(script: &mut String, spec: &TargetToolchainRootValidationSpec<'_>) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "{i}if [ -n \"${root}\" ]; then\n",
                "{i}  for target_required_tool in {tools}; do\n",
                "{i}    if [ ! -x \"$target_required_tool\" ]; then printf '%s\\n' \"{incomplete}: $target_required_tool\" >&2; exit {exit}; fi\n",
                "{i}  done\n",
                "{i}  for target_required_file in \"${root}/${sysroot}/lib/libc.so\" \"${root}/${sysroot}/lib/libgcc_s.so.1\"; do\n",
                "{i}    if [ ! -f \"$target_required_file\" ]; then printf '%s\\n' \"{incomplete}: $target_required_file\" >&2; exit {exit}; fi\n",
                "{i}  done\n",
                "{i}fi\n",
            ),
            i = spec.indent,
            root = spec.root_var,
            tools = spec.required_tools,
            sysroot = spec.sysroot_var,
            incomplete = FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_INCOMPLETE,
            exit = spec.exit_code,
        ),
    );
}

pub(super) fn push_rustc_source_target_toolchain_root_preference(script: &mut String) {
    let candidates = musl_target_tool_program_candidates_shell_words("gcc");
    push_target_toolchain_root_preference(script, &TargetToolchainRootPreferenceSpec {
        root_var: FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_VAR,
        cc_var: RUSTC_SOURCE_TARGET_CC_VAR,
        candidates_expr: &candidates,
        exit_code: RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
        log_label: "Rust bootstrap ",
    });
}

pub(super) fn push_rustc_source_target_toolchain_root_validation(script: &mut String) {
    let required_tools = format!(
        "\"${RUSTC_SOURCE_TARGET_CXX_VAR}\" \"${RUSTC_SOURCE_TARGET_AR_VAR}\" \"${RUSTC_SOURCE_TARGET_RANLIB_VAR}\" \"$target_tool_dir/$target_tool_prefix-objcopy\""
    );
    push_target_toolchain_root_validation(script, &TargetToolchainRootValidationSpec {
        indent: "  ",
        root_var: FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_VAR,
        required_tools: &required_tools,
        sysroot_var: "MANTLE_TARGET_MUSL_SOURCE_ROOT_SYSROOT",
        exit_code: RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
    });
}

pub(super) fn push_first_stage_target_toolchain_root_preference(script: &mut String) {
    push_target_toolchain_root_preference(script, &TargetToolchainRootPreferenceSpec {
        root_var: "target_toolchain_root",
        cc_var: "TARGET_CC_PROGRAM",
        candidates_expr: "$TARGET_CC_PROGRAM_CANDIDATES",
        exit_code: FIRST_STAGE_BUILD_FAILED_EXIT_CODE,
        log_label: "",
    });
}

pub(super) fn push_first_stage_target_toolchain_root_validation(script: &mut String) {
    push_target_toolchain_root_validation(script, &TargetToolchainRootValidationSpec {
        indent: "",
        root_var: "target_toolchain_root",
        required_tools: "\"$target_tool_dir/$target_cxx_program\" \"$target_tool_dir/$target_ar_program\" \"$target_tool_dir/$target_ranlib_program\" \"$target_tool_dir/$target_objcopy_program\"",
        sysroot_var: "TARGET_MUSL_SOURCE_ROOT_SYSROOT",
        exit_code: FIRST_STAGE_BUILD_FAILED_EXIT_CODE,
    });
}

pub(super) fn push_rustc_source_build_tool_discovery(
    script: &mut String,
    full_source_context: Option<&FullSourceRustExecutionContext>,
) -> Result<(), RustSourceProviderError> {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    if let Some(context) = full_source_context {
        push_full_source_tool_bindings(script, context)?;
        script.push_str("export CFLAGS=\"$MANTLE_LINUX_HEADERS_CFLAGS\"\n");
        script.push_str("export CPPFLAGS=\"$MANTLE_LINUX_HEADERS_CFLAGS\"\n");
        script.push_str("export CXXFLAGS=\"$MANTLE_LINUX_HEADERS_CFLAGS\"\n");
        push_rustc_source_explicit_target_compiler(script);
    } else {
        push_rustc_source_make_and_cmake_discovery(script);
        push_rustc_source_target_compiler_discovery(script);
    }
    push_rustc_source_target_tool_prefix(script);
    push_rustc_source_target_runtime_config(script, full_source_context.is_none());
    Ok(())
}

pub(super) fn push_rustc_source_explicit_target_compiler(script: &mut String) {
    script.push_str("MANTLE_TARGET_MUSL_MACHINE_ALIASES=");
    script.push_str(&shell_quote(&musl_target_machine_aliases_shell_words()));
    script.push('\n');
    script.push_str("MANTLE_TARGET_MUSL_SOURCE_ROOT_SYSROOT=");
    script.push_str(&shell_quote(FIRST_STAGE_SOURCE_ROOT_MUSL_PREFIX));
    script.push('\n');
    script.push_str("if [ ! -x \"$MANTLE_TARGET_CC\" ]; then printf '%s\\n' 'receipt-bound Rust target compiler is missing' >&2; exit ");
    script.push_str(&RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE.to_string());
    script.push_str("; fi\n");
    script.push_str("target_tool_dir=${MANTLE_TARGET_CC%/*}\n");
    script.push_str("target_cc_basename=${MANTLE_TARGET_CC##*/}\n");
    script.push_str("target_cc_machine=$(\"$MANTLE_TARGET_CC\" -dumpmachine 2>/dev/null || true)\n");
    script.push_str("case \" $MANTLE_TARGET_MUSL_MACHINE_ALIASES \" in *\" $target_cc_machine \"*) ;; *) printf '%s\\n' \"receipt-bound Rust target compiler machine is invalid: $target_cc_machine\" >&2; exit ");
    script.push_str(&RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE.to_string());
    script.push_str(" ;; esac\n");
}

pub(super) fn push_rustc_source_make_and_cmake_discovery(script: &mut String) {
    for (env_var, default_program, path_var, dir_var, fallback_glob, label) in [
        (
            "MAKE_PROGRAM",
            FIRST_STAGE_MAKE_PROGRAM,
            "make_path",
            "make_dir",
            FIRST_STAGE_MAKE_FALLBACK_GLOB,
            "make",
        ),
        (
            "CMAKE_PROGRAM",
            FIRST_STAGE_CMAKE_PROGRAM,
            "cmake_path",
            "cmake_dir",
            FIRST_STAGE_CMAKE_FALLBACK_GLOB,
            "cmake",
        ),
    ] {
        push_fmt(
            script,
            format_args!(
                concat!(
                    "{env}=${{{env}:-{default}}}\n",
                    "{path}=$(command -v \"${env}\" 2>/dev/null || true)\n",
                    "if [ -z \"${path}\" ]; then\n",
                    "  for candidate in {glob}; do\n",
                    "    if [ -x \"$candidate\" ]; then {path}=\"$candidate\"; break; fi\n",
                    "  done\n",
                    "fi\n",
                    "if [ -n \"${path}\" ]; then\n",
                    "  {env}=\"${path}\"\n",
                    "  {dir}=${{{path}%/*}}\n",
                    "  PATH=\"${dir}:$PATH\"\n",
                    "  export {env} PATH\n",
                    "  printf '%s\\n' \"using Rust bootstrap {label}: ${path}\"\n",
                    "else\n",
                    "  printf '%s\\n' 'Rust bootstrap {label} was not found in PATH or fallback store paths' >&2\n",
                    "fi\n",
                ),
                env = env_var,
                default = default_program,
                path = path_var,
                dir = dir_var,
                glob = fallback_glob,
                label = label,
            ),
        );
    }
}

pub(super) fn push_rustc_source_target_compiler_discovery(script: &mut String) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "{cc}=${{{cc}:-}}\n",
                "MANTLE_TARGET_MUSL_MACHINE_ALIASES={aliases}\n",
                "MANTLE_TARGET_MUSL_SOURCE_ROOT_SYSROOT={sysroot}\n",
            ),
            cc = RUSTC_SOURCE_TARGET_CC_VAR,
            aliases = shell_quote(&musl_target_machine_aliases_shell_words()),
            sysroot = shell_quote(FIRST_STAGE_SOURCE_ROOT_MUSL_PREFIX),
        ),
    );
    push_rustc_source_target_toolchain_root_preference(script);
    push_fmt(
        script,
        format_args!(
            concat!(
                "if [ -z \"${cc}\" ]; then\n",
                "  for candidate_name in {candidates}; do\n",
                "    if command -v \"$candidate_name\" >/dev/null 2>&1; then {cc}=\"$(command -v \"$candidate_name\")\"; break; fi\n",
                "  done\n",
                "fi\n",
                "if [ -z \"${cc}\" ]; then\n",
                "  for candidate in {glob}; do\n",
                "    if [ -x \"$candidate\" ]; then {cc}=\"$candidate\"; break; fi\n",
                "  done\n",
                "fi\n",
                "if [ -n \"${cc}\" ]; then\n",
                "  target_tool_dir=${{{cc}%/*}}\n",
                "  target_cc_basename=${{{cc}##*/}}\n",
                "  target_cc_machine=$(\"${cc}\" -dumpmachine 2>/dev/null || true)\n",
                "  case \" $MANTLE_TARGET_MUSL_MACHINE_ALIASES \" in *\" $target_cc_machine \"*) ;; *) printf '%s\\n' \"Rust bootstrap target gcc machine expected one of: $MANTLE_TARGET_MUSL_MACHINE_ALIASES; got $target_cc_machine\" >&2; if [ -n \"${root_env}\" ]; then exit {exit}; else {cc}=; fi ;; esac\n",
                "fi\n",
            ),
            cc = RUSTC_SOURCE_TARGET_CC_VAR,
            candidates = musl_target_tool_program_candidates_shell_words("gcc"),
            glob = FIRST_STAGE_TARGET_MUSL_GCC_FALLBACK_GLOB,
            root_env = FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_VAR,
            exit = RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
        ),
    );
}

pub(super) fn push_rustc_source_target_tool_prefix(script: &mut String) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "if [ -n \"${cc}\" ]; then\n",
                "  case \"$target_cc_basename\" in *-gcc) target_tool_prefix=${{target_cc_basename%-gcc}} ;; *) target_tool_prefix= ;; esac\n",
                "  if [ -z \"$target_tool_prefix\" ]; then if [ -n \"${root_env}\" ]; then printf '%s\\n' {incomplete} >&2; exit {exit}; else {cc}=; fi; fi\n",
                "fi\n",
                "if [ -n \"${cc}\" ]; then\n",
                "  {cxx}=\"$target_tool_dir/$target_tool_prefix-g++\"\n",
                "  {ar}=\"$target_tool_dir/$target_tool_prefix-ar\"\n",
                "  {ranlib}=\"$target_tool_dir/$target_tool_prefix-ranlib\"\n",
            ),
            cc = RUSTC_SOURCE_TARGET_CC_VAR,
            root_env = FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_VAR,
            incomplete = shell_quote(FIRST_STAGE_TARGET_TOOLCHAIN_ROOT_INCOMPLETE),
            exit = RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
            cxx = RUSTC_SOURCE_TARGET_CXX_VAR,
            ar = RUSTC_SOURCE_TARGET_AR_VAR,
            ranlib = RUSTC_SOURCE_TARGET_RANLIB_VAR,
        ),
    );
    push_rustc_source_target_toolchain_root_validation(script);
}

pub(super) fn push_rustc_source_target_runtime_config(script: &mut String, allow_nix_host_fallback: bool) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "  target_wrapper_root=${{target_tool_dir%/*}}\n",
                "  {musl}=\n",
                "  if [ -f \"$target_wrapper_root/{support}/{orig_libc}\" ]; then\n",
                "    IFS= read -r {musl} < \"$target_wrapper_root/{support}/{orig_libc}\" || true\n",
                "  fi\n",
                "  if [ -z \"${musl}\" ] && [ -f \"$target_wrapper_root/$MANTLE_TARGET_MUSL_SOURCE_ROOT_SYSROOT/lib/libc.a\" ]; then\n",
                "    {musl}=\"$target_wrapper_root/$MANTLE_TARGET_MUSL_SOURCE_ROOT_SYSROOT\"\n",
                "  fi\n",
                "  if [ -x \"${cxx}\" ] && [ -x \"${ar}\" ] && [ -x \"${ranlib}\" ] && [ -n \"${musl}\" ] && [ -f \"${musl}/lib/libc.a\" ] && [ -f \"${musl}/lib/crt1.o\" ] && [ -f \"${musl}/lib/rcrt1.o\" ]; then\n",
            ),
            musl = RUSTC_SOURCE_TARGET_MUSL_ROOT_VAR,
            support = FIRST_STAGE_TARGET_NIX_SUPPORT_DIR,
            orig_libc = FIRST_STAGE_TARGET_NIX_ORIG_LIBC_FILE,
            cxx = RUSTC_SOURCE_TARGET_CXX_VAR,
            ar = RUSTC_SOURCE_TARGET_AR_VAR,
            ranlib = RUSTC_SOURCE_TARGET_RANLIB_VAR,
        ),
    );
    push_rustc_source_target_linker_wrapper(script);
    script.push_str(concat!(
        "    if [ \"$MANTLE_HOST_TRIPLE\" = \"$MANTLE_TARGET_TRIPLE\" ]; then\n",
        "      PATH=\"$target_alias_dir:$target_tool_dir:$PATH\"\n",
        "    else\n",
        "      host_cc_path=$(command -v cc 2>/dev/null || true)\n",
        "      host_cc_machine=\n",
        "      if [ -n \"$host_cc_path\" ]; then host_cc_machine=$(\"$host_cc_path\" -dumpmachine 2>/dev/null || true); fi\n",
        "      case \"$host_cc_machine\" in \"$MANTLE_HOST_TRIPLE\"|x86_64-linux-gnu) ;; *) host_cc_path= ;; esac\n",
    ));
    if allow_nix_host_fallback {
        script.push_str(concat!(
            "      if [ -z \"$host_cc_path\" ]; then\n",
            "        for candidate in /nix/store/*-bootstrap-stage*-gcc-wrapper-*/bin/cc /nix/store/*-gcc-wrapper-*/bin/cc; do\n",
            "          if [ ! -x \"$candidate\" ]; then continue; fi\n",
            "          host_cc_machine=$(\"$candidate\" -dumpmachine 2>/dev/null || true)\n",
            "          case \"$host_cc_machine\" in \"$MANTLE_HOST_TRIPLE\"|x86_64-linux-gnu) host_cc_path=\"$candidate\"; break ;; esac\n",
            "        done\n",
            "      fi\n",
        ));
    }
    push_fmt(
        script,
        format_args!(
            concat!(
                "      if [ -z \"$host_cc_path\" ]; then printf '%s\\n' 'GNU host cc is required for Rust bootstrap host builds' >&2; exit 3; fi\n",
                "      host_cc_dir=${{host_cc_path%/*}}\n",
                "      PATH=\"$host_cc_dir:$target_tool_dir:$PATH\"\n",
                "      if [ \"$(cc -dumpmachine 2>/dev/null || true)\" != \"$host_cc_machine\" ]; then printf '%s\\n' 'Rust bootstrap host PATH did not select the verified GNU cc' >&2; exit 3; fi\n",
                "      printf '%s\\n' \"using Rust bootstrap host compiler: $host_cc_path ($host_cc_machine)\"\n",
                "    fi\n",
                "    export {cc} {cxx} {ar} {ranlib} {musl} PATH\n",
                "    printf '%s\\n' \"using Rust bootstrap target linker wrapper: $target_alias_dir/cc -> $target_cc_path; runtime CRT/unwind dir: $target_runtime_dir\"\n",
                "  else\n",
                "    printf '%s\\n' \"Rust bootstrap target tool directory is incomplete: $target_tool_dir\" >&2\n",
                "    {cc}=\n",
                "  fi\n",
                "else\n",
                "  printf '%s\\n' 'Rust bootstrap target musl compiler was not found in PATH or fallback store paths' >&2\n",
                "fi\n",
            ),
            cc = RUSTC_SOURCE_TARGET_CC_VAR,
            cxx = RUSTC_SOURCE_TARGET_CXX_VAR,
            ar = RUSTC_SOURCE_TARGET_AR_VAR,
            ranlib = RUSTC_SOURCE_TARGET_RANLIB_VAR,
            musl = RUSTC_SOURCE_TARGET_MUSL_ROOT_VAR,
        ),
    );
}

pub(super) fn push_target_libgcc_shared_copy(
    script: &mut String,
    indent: &str,
    musl_lib_dir: &str,
    sysroot_var: &str,
    copy_cmd: &str,
) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "{i}for target_libgcc_shared_name in {shared} {versioned}; do\n",
                "{i}  for target_libgcc_shared_dir in {musl_lib} \"$target_orig_cc_root/${sysroot}/lib\" \"$target_gcc_crt_dir\"; do\n",
                "{i}    if [ -f \"$target_libgcc_shared_dir/$target_libgcc_shared_name\" ]; then {cp} \"$target_libgcc_shared_dir/$target_libgcc_shared_name\" \"$target_runtime_dir/$target_libgcc_shared_name\"; break; fi\n",
                "{i}  done\n",
                "{i}done\n",
            ),
            i = indent,
            shared = FIRST_STAGE_TARGET_MUSL_LIBGCC_SHARED_OBJECT,
            versioned = FIRST_STAGE_TARGET_MUSL_LIBGCC_VERSIONED_SHARED_OBJECT,
            musl_lib = musl_lib_dir,
            sysroot = sysroot_var,
            cp = copy_cmd,
        ),
    );
}

pub(super) struct TargetCrtStagingSpec<'a> {
    pub(super) indent: &'a str,
    pub(super) copy_cmd: &'a str,
    pub(super) musl_lib_prefix: &'a str,
    pub(super) pre_objcopy_check: Option<&'a str>,
}

pub(super) fn push_target_crt_and_unwind_staging(script: &mut String, spec: &TargetCrtStagingSpec<'_>) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "{i}mkdir -p \"$target_alias_dir\" \"$target_runtime_dir\"\n",
                "{i}for crt_name in crt1.o {pie_crt} rcrt1.o crti.o crtn.o; do rm -f \"$target_runtime_dir/$crt_name\"; {cp} \"{musl_lib}/$crt_name\" \"$target_runtime_dir/$crt_name\"; done\n",
                "{i}for crt_name in crtbeginS.o crtendS.o; do rm -f \"$target_runtime_dir/$crt_name\"; {cp} \"$target_gcc_crt_dir/$crt_name\" \"$target_runtime_dir/$crt_name\"; done\n",
            ),
            i = spec.indent,
            pie_crt = FIRST_STAGE_TARGET_MUSL_DYNAMIC_PIE_CRT_OBJECT,
            cp = spec.copy_cmd,
            musl_lib = spec.musl_lib_prefix,
        ),
    );
    if let Some(check) = spec.pre_objcopy_check {
        script.push_str(check);
    }
    push_fmt(
        script,
        format_args!(
            concat!(
                "{i}target_crtbegin_no_frame_init=\"$target_runtime_dir/crtbeginS.o.no-frame-init\"\n",
                "{i}rm -f \"$target_crtbegin_no_frame_init\"\n",
                "{i}\"$target_tool_dir/$target_objcopy_program\" --remove-section .init_array --remove-section .rela.init_array --remove-section .fini_array --remove-section .rela.fini_array \"$target_runtime_dir/crtbeginS.o\" \"$target_crtbegin_no_frame_init\"\n",
                "{i}rm -f \"$target_runtime_dir/crtbeginS.o\"\n",
                "{i}{cp} \"$target_crtbegin_no_frame_init\" \"$target_runtime_dir/crtbeginS.o\"\n",
                "{i}rm -f \"$target_crtbegin_no_frame_init\"\n",
                "{i}target_unwind_archive=\"$target_gcc_crt_dir/libgcc_eh.a\"\n",
                "{i}if [ ! -f \"$target_unwind_archive\" ]; then target_unwind_archive=\"$target_gcc_crt_dir/libgcc.a\"; fi\n",
                "{i}rm -f \"$target_runtime_dir/libunwind.a\"; {cp} \"$target_unwind_archive\" \"$target_runtime_dir/libunwind.a\"\n",
            ),
            i = spec.indent,
            cp = spec.copy_cmd,
        ),
    );
}

pub(super) fn push_printf_script_file(
    script: &mut String,
    indent: &str,
    target_expr: &str,
    shebang_expr: &str,
    lines: &[&str],
) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    push_fmt(script, format_args!("{indent}printf '%s\\n' {shebang_expr} > {target_expr}\n"));
    for line in lines {
        push_fmt(script, format_args!("{indent}printf '%s\\n' {line} >> {target_expr}\n"));
    }
    push_fmt(script, format_args!("{indent}chmod +x {target_expr}\n"));
}

pub(super) struct TargetCcWrapperSpec<'a> {
    pub(super) indent: &'a str,
    pub(super) shebang_expr: &'a str,
    pub(super) arg_scan_lines: &'a [&'a str],
    pub(super) static_remap_lines: &'a [&'a str],
    pub(super) link_phase_lines: &'a [&'a str],
}

pub(super) fn push_target_cc_wrapper(script: &mut String, spec: &TargetCcWrapperSpec<'_>) {
    let crt_remap_line = format!(
        "'    crt1.o|*/crt1.o|{FIRST_STAGE_TARGET_MUSL_DYNAMIC_PIE_CRT_OBJECT}|*/{FIRST_STAGE_TARGET_MUSL_DYNAMIC_PIE_CRT_OBJECT}|crti.o|*/crti.o|crtn.o|*/crtn.o|crtbeginS.o|*/crtbeginS.o|crtendS.o|*/crtendS.o) mapped_arg=\"$target_runtime_dir/${{arg##*/}}\" ;;'"
    );
    let exec_line = format!(
        "'exec \"$target_cc_path\" -D{FIRST_STAGE_TARGET_LARGEFILE64_FEATURE_DEFINE} {FIRST_STAGE_TARGET_NO_ASYNC_UNWIND_TABLES_FLAG} -B\"$target_runtime_dir/\" -L\"$target_runtime_dir\" \"$@\"'"
    );
    let mut lines: Vec<&str> = Vec::with_capacity(
        spec.arg_scan_lines.len() + spec.static_remap_lines.len() + spec.link_phase_lines.len() + 16,
    );
    lines.extend_from_slice(&[
        "'set -eu'",
        "\"target_cc_path=\\\"\\${MANTLE_TARGET_CC_PATH:-$target_cc_path}\\\"\"",
        "\"target_runtime_dir=\\\"$target_runtime_dir\\\"\"",
    ]);
    lines.extend_from_slice(spec.arg_scan_lines);
    lines.extend_from_slice(&[
        "'mapped_args_set=false'",
        "'for arg in \"$@\"; do'",
        "'  case \"$arg\" in'",
        "'    rcrt1.o|*/rcrt1.o) mapped_arg=\"$target_runtime_dir/crt1.o\" ;;'",
        &crt_remap_line,
    ]);
    lines.extend_from_slice(spec.static_remap_lines);
    lines.extend_from_slice(&[
        "'    -static-pie) if [ \"$dynamic_rustc_link\" = true ] || [ \"$shared_link\" = true ]; then continue; else mapped_arg=\"-static\"; fi ;;'",
        "'    *) mapped_arg=\"$arg\" ;;'",
        "'  esac'",
        "'  if [ \"$mapped_args_set\" = false ]; then set -- \"$mapped_arg\"; mapped_args_set=true; else set -- \"$@\" \"$mapped_arg\"; fi'",
        "'done'",
        "'if [ \"$mapped_args_set\" = false ]; then set --; fi'",
    ]);
    lines.extend_from_slice(spec.link_phase_lines);
    lines.push(&exec_line);
    push_printf_script_file(script, spec.indent, "\"$target_alias_dir/cc\"", spec.shebang_expr, &lines);
}

pub(super) fn push_rustc_source_target_libgcc_shared_copy(script: &mut String) {
    let musl_lib_dir = format!("\"${{{RUSTC_SOURCE_TARGET_MUSL_ROOT_VAR}}}/lib\"");
    push_target_libgcc_shared_copy(script, "    ", &musl_lib_dir, "MANTLE_TARGET_MUSL_SOURCE_ROOT_SYSROOT", "cp");
}

pub(super) fn push_rustc_source_target_linker_wrapper(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    push_rustc_source_target_linker_runtime(script);
    push_rustc_source_target_cc_wrapper(script);
    push_rustc_source_target_companion_wrappers(script);
}

pub(super) fn push_rustc_source_target_linker_runtime(script: &mut String) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "    target_cc_path=\"${cc}\"\n",
                "    target_cxx_path=\"${cxx}\"\n",
                "    target_ar_path=\"${ar}\"\n",
                "    target_ranlib_path=\"${ranlib}\"\n",
                "    target_objcopy_program=$target_tool_prefix-objcopy\n",
                "    target_orig_cc_root=\"$target_wrapper_root\"\n",
                "    if [ -f \"$target_wrapper_root/{support}/{orig_cc}\" ]; then\n",
                "      IFS= read -r target_orig_cc_root < \"$target_wrapper_root/{support}/{orig_cc}\" || true\n",
                "    fi\n",
                "    target_gcc_crt_machine=$target_cc_machine\n",
                "    target_gcc_version=$(\"$target_cc_path\" -dumpfullversion 2>/dev/null || \"$target_cc_path\" -dumpversion 2>/dev/null || true)\n",
                "    target_gcc_crt_dir=\"$target_orig_cc_root/lib/gcc/$target_gcc_crt_machine/$target_gcc_version\"\n",
                "    if [ ! -f \"$target_gcc_crt_dir/crtbeginS.o\" ]; then for candidate_dir in \"$target_orig_cc_root\"/lib/gcc/\"$target_gcc_crt_machine\"/*; do if [ -f \"$candidate_dir/crtbeginS.o\" ]; then target_gcc_crt_dir=\"$candidate_dir\"; break; fi; done; fi\n",
                "    if [ ! -f \"${musl}/lib/crt1.o\" ] || [ ! -f \"${musl}/lib/{pie_crt}\" ] || [ ! -f \"${musl}/lib/rcrt1.o\" ] || [ ! -f \"${musl}/lib/crti.o\" ] || [ ! -f \"${musl}/lib/crtn.o\" ] || [ ! -f \"$target_gcc_crt_dir/crtbeginS.o\" ] || [ ! -f \"$target_gcc_crt_dir/crtendS.o\" ] || [ ! -f \"$target_gcc_crt_dir/libgcc.a\" ] || [ ! -x \"$target_tool_dir/$target_objcopy_program\" ]; then printf '%s\\n' 'Rust bootstrap target toolchain does not expose musl/gcc CRT, unwinder, and objcopy objects' >&2; exit {exit}; fi\n",
                "    target_alias_dir=\"$MANTLE_BUILD_DIR/{alias_dir}\"\n",
                "    target_runtime_dir=\"$MANTLE_BUILD_DIR/{runtime_dir}\"\n",
            ),
            cc = RUSTC_SOURCE_TARGET_CC_VAR,
            cxx = RUSTC_SOURCE_TARGET_CXX_VAR,
            ar = RUSTC_SOURCE_TARGET_AR_VAR,
            ranlib = RUSTC_SOURCE_TARGET_RANLIB_VAR,
            support = FIRST_STAGE_TARGET_NIX_SUPPORT_DIR,
            orig_cc = FIRST_STAGE_TARGET_NIX_ORIG_CC_FILE,
            musl = RUSTC_SOURCE_TARGET_MUSL_ROOT_VAR,
            pie_crt = FIRST_STAGE_TARGET_MUSL_DYNAMIC_PIE_CRT_OBJECT,
            exit = RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
            alias_dir = RUSTC_SOURCE_TARGET_LINKER_ALIAS_DIR,
            runtime_dir = RUSTC_SOURCE_TARGET_LINKER_RUNTIME_DIR,
        ),
    );
    let musl_lib = format!("${RUSTC_SOURCE_TARGET_MUSL_ROOT_VAR}/lib");
    push_target_crt_and_unwind_staging(script, &TargetCrtStagingSpec {
        indent: "    ",
        copy_cmd: "cp",
        musl_lib_prefix: &musl_lib,
        pre_objcopy_check: None,
    });
    push_fmt(
        script,
        format_args!(
            concat!(
                "    if [ ! -f \"${{{musl}}}/lib/{libc_so}\" ]; then printf '%s\\n' 'Rust bootstrap target musl libc.so missing for dynamic compiler host links' >&2; exit {exit}; fi\n",
                "    rm -f \"$target_runtime_dir/{libc_so}\"; cp \"${{{musl}}}/lib/{libc_so}\" \"$target_runtime_dir/{libc_so}\"\n",
                "    rm -f \"$target_runtime_dir/libgcc.a\"; cp \"$target_gcc_crt_dir/libgcc.a\" \"$target_runtime_dir/libgcc.a\"\n",
                "    rm -f \"$target_runtime_dir/{libgcc_so}\" \"$target_runtime_dir/{libgcc_so1}\"\n",
            ),
            musl = RUSTC_SOURCE_TARGET_MUSL_ROOT_VAR,
            libc_so = FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT,
            exit = RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
            libgcc_so = FIRST_STAGE_TARGET_MUSL_LIBGCC_SHARED_OBJECT,
            libgcc_so1 = FIRST_STAGE_TARGET_MUSL_LIBGCC_VERSIONED_SHARED_OBJECT,
        ),
    );
    push_rustc_source_target_libgcc_shared_copy(script);
}

pub(crate) fn push_rustc_source_target_cc_wrapper(script: &mut String) {
    let link_dispatch_line = format!(
        "'if [ \"$link_command\" = true ] && [ \"$shared_link\" = true ]; then set -- \"$@\" -Wl,-Bstatic -lunwind -lgcc -Wl,-Bdynamic; elif [ \"$link_command\" = true ] && {{ [ \"$dynamic_rustc_link\" = true ] || [ \"$dynamic_executable_link\" = true ]; }}; then set -- \"$@\" -no-pie -Wl,-Bdynamic \"-Wl,-dynamic-linker,$target_runtime_dir/{FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT}\" -Wl,--start-group -latomic -lunwind -lgcc -Wl,--end-group; elif [ \"$link_command\" = true ] && [ \"$static_support_link\" = true ]; then set -- \"$@\" -static -Wl,--start-group -latomic -lunwind -lgcc -Wl,--end-group; fi'"
    );
    push_target_cc_wrapper(script, &TargetCcWrapperSpec {
        indent: "    ",
        shebang_expr: "'#!/bin/sh'",
        arg_scan_lines: &[
            "'output_path='",
            "'previous_arg='",
            "'for arg in \"$@\"; do'",
            "'  if [ \"$previous_arg\" = \"-o\" ]; then output_path=\"$arg\"; previous_arg=; continue; fi'",
            "'  if [ \"$arg\" = \"-o\" ]; then previous_arg=-o; continue; fi'",
            "'done'",
            "'dynamic_rustc_link=false'",
            "'case \"$output_path\" in'",
            "'  */stage1/bin/rustc|stage1/bin/rustc|*/stage2/bin/rustc|stage2/bin/rustc) dynamic_rustc_link=true ;;'",
            "'esac'",
            "'shared_link=false'",
            "'for arg in \"$@\"; do'",
            "'  case \"$arg\" in'",
            "'    -shared|-dynamiclib) shared_link=true ;;'",
            "'  esac'",
            "'done'",
        ],
        static_remap_lines: &[
            "'    -lgcc_s) continue ;;'",
            "'    -static) if [ \"$dynamic_rustc_link\" = true ] || [ \"$shared_link\" = true ]; then continue; else mapped_arg=\"$arg\"; fi ;;'",
        ],
        link_phase_lines: &[
            "'link_command=true'",
            "'static_support_link=true'",
            "'dynamic_executable_link=false'",
            "'shared_link=false'",
            "'for arg in \"$@\"; do'",
            "'  case \"$arg\" in'",
            "'    -c|-S|-E) link_command=false ;;'",
            "'    -pie) static_support_link=false; dynamic_executable_link=true ;;'",
            "'    -shared|-dynamiclib) static_support_link=false; shared_link=true ;;'",
            "'  esac'",
            "'done'",
            &link_dispatch_line,
        ],
    });
}

pub(super) fn push_rustc_source_target_companion_wrappers(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    push_printf_script_file(script, "    ", "\"$target_alias_dir/c++\"", "'#!/bin/sh'", &[
        "'set -eu'",
        "\"MANTLE_TARGET_CC_PATH=\\\"$target_cxx_path\\\"\"",
        "'export MANTLE_TARGET_CC_PATH'",
        "\"exec \\\"$target_alias_dir/cc\\\" \\\"\\$@\\\"\"",
    ]);
    script.push_str("    for target_tool in ar ranlib; do case \"$target_tool\" in ar) target_program=\"$target_ar_path\" ;; ranlib) target_program=\"$target_ranlib_path\" ;; esac; printf '%s\\n' '#!/bin/sh' > \"$target_alias_dir/$target_tool\"; printf '%s\\n' \"exec \\\"$target_program\\\" \\\"\\$@\\\"\" >> \"$target_alias_dir/$target_tool\"; chmod +x \"$target_alias_dir/$target_tool\"; done\n");
    push_first_stage_target_musl_libatomic_shim(script);
    push_fmt(
        script,
        format_args!(
            concat!(
                "    {cc}=\"$target_alias_dir/cc\"\n",
                "    {cxx}=\"$target_alias_dir/c++\"\n",
                "    {ar}=\"$target_alias_dir/ar\"\n",
                "    {ranlib}=\"$target_alias_dir/ranlib\"\n",
            ),
            cc = RUSTC_SOURCE_TARGET_CC_VAR,
            cxx = RUSTC_SOURCE_TARGET_CXX_VAR,
            ar = RUSTC_SOURCE_TARGET_AR_VAR,
            ranlib = RUSTC_SOURCE_TARGET_RANLIB_VAR,
        ),
    );
}

pub(super) fn push_rustc_source_build_target_tool_config(script: &mut String) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "if [ -n \"${cc}\" ] && [ -n \"${cxx}\" ] && [ -n \"${ar}\" ] && [ -n \"${ranlib}\" ] && [ -n \"${musl}\" ]; then\n",
                "  cat >> \"$CONFIG\" <<MANTLE_RUST_TARGET_CONFIG\n",
                "[target.$MANTLE_TARGET_TRIPLE]\n",
                "cc = \"${cc}\"\n",
                "cxx = \"${cxx}\"\n",
                "ar = \"${ar}\"\n",
                "ranlib = \"${ranlib}\"\n",
                "linker = \"${cc}\"\n",
                "musl-root = \"${musl}\"\n",
                "crt-static = false\n",
                "MANTLE_RUST_TARGET_CONFIG\n",
                "fi\n",
            ),
            cc = RUSTC_SOURCE_TARGET_CC_VAR,
            cxx = RUSTC_SOURCE_TARGET_CXX_VAR,
            ar = RUSTC_SOURCE_TARGET_AR_VAR,
            ranlib = RUSTC_SOURCE_TARGET_RANLIB_VAR,
            musl = RUSTC_SOURCE_TARGET_MUSL_ROOT_VAR,
        ),
    );
}

pub(super) fn push_rustc_source_bootstrap_workspace_isolation(script: &mut String) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "BOOTSTRAP_MANIFEST=\"$MANTLE_RUST_SOURCE/{bootstrap}\"\n",
                "if [ ! -f \"$BOOTSTRAP_MANIFEST\" ]; then\n",
                "  printf '%s\\n' 'Rust bootstrap manifest missing for workspace isolation' >&2\n",
                "  exit 4\n",
                "fi\n",
                "for workspace_boundary_manifest in \"$BOOTSTRAP_MANIFEST\" \"$MANTLE_RUST_SOURCE/{cranelift}\" \"$MANTLE_RUST_SOURCE/{gcc}\"; do\n",
                "  if [ ! -f \"$workspace_boundary_manifest\" ]; then continue; fi\n",
                "  workspace_boundary_seen=0\n",
                "  while IFS= read -r workspace_boundary_line; do\n",
                "    if [ \"$workspace_boundary_line\" = '[workspace]' ]; then workspace_boundary_seen=1; break; fi\n",
                "  done < \"$workspace_boundary_manifest\"\n",
                "  if [ \"$workspace_boundary_seen\" = 0 ]; then\n",
                "    printf '\\n[workspace]\\n' >> \"$workspace_boundary_manifest\"\n",
                "    printf '%s\\n' \"isolated Rust Cargo workspace: $workspace_boundary_manifest\"\n",
                "  fi\n",
                "done\n",
            ),
            bootstrap = RUSTC_SOURCE_BOOTSTRAP_MANIFEST,
            cranelift = RUSTC_SOURCE_CRANELIFT_MANIFEST,
            gcc = RUSTC_SOURCE_CODEGEN_GCC_MANIFEST,
        ),
    );
}

pub(super) struct RustBuildGoals<'a>(&'a str);

impl<'a> From<&'a str> for RustBuildGoals<'a> {
    fn from(value: &'a str) -> Self {
        Self(value)
    }
}

pub(super) struct RustBootstrapToolsJson<'a>(&'a str);

impl<'a> From<&'a str> for RustBootstrapToolsJson<'a> {
    fn from(value: &'a str) -> Self {
        Self(value)
    }
}

pub(super) fn push_rustc_source_build_script_launch<'a>(
    script: &mut String,
    goals: impl Into<RustBuildGoals<'a>>,
    bootstrap_tools_json: impl Into<RustBootstrapToolsJson<'a>>,
) {
    let goals = goals.into().0;
    let bootstrap_tools_json = bootstrap_tools_json.into().0;
    script.push_str(
        "MANTLE_BOOTSTRAP_PROVIDER=\"$BOOTSTRAP_PROVIDER\" MANTLE_STAGE_OUTPUT=\"$STAGE_OUTPUT\" MANTLE_BUILD_DIR=\"$BUILD_DIR\" MANTLE_RUST_SOURCE=\"$RUST_SOURCE\" MANTLE_RUST_BUILD_GOALS=",
    );
    script.push_str(&shell_quote(goals));
    script.push_str(" MANTLE_RUST_BOOTSTRAP_TOOLS=");
    script.push_str(&shell_quote(bootstrap_tools_json));
    script.push_str(
        " MANTLE_RUST_VERSION=\"$RUSTC_VERSION\" MANTLE_HOST_TRIPLE=\"$HOST_TRIPLE\" MANTLE_TARGET_TRIPLE=\"$TARGET_TRIPLE\" \"$SHELL_PROGRAM\" \"$RESOLVED_BUILD_SCRIPT\"\n",
    );
}

pub(super) fn push_rustc_stage_script_build_commands(
    script: &mut String,
    stage_label: &str,
    goals: &str,
    bootstrap_tools_json: &str,
    require_rustdoc: bool,
) {
    script.push_str("mkdir -p \"$BUILD_DIR\" \"$STAGE_OUTPUT\"\n");
    push_rustc_source_build_script_launch(script, goals, bootstrap_tools_json);
    for (path_expr, product) in [
        ("\"$STAGE_OUTPUT/bin/rustc\"", "bin/rustc"),
        ("\"$STAGE_OUTPUT/bin/cargo\"", "bin/cargo"),
    ] {
        let msg = format!("{stage_label} build did not produce {product}");
        push_required_shell_path_file_check(script, path_expr, msg.as_str(), RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE);
    }
    if require_rustdoc {
        let msg = format!("{stage_label} build did not produce bin/rustdoc");
        push_required_shell_path_file_check(
            script,
            "\"$STAGE_OUTPUT/bin/rustdoc\"",
            msg.as_str(),
            RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE,
        );
    }
    for (dir_expr, product) in [
        ("\"$STAGE_OUTPUT/lib/rustlib/$HOST_TRIPLE/lib\"", "host rustlib"),
        ("\"$STAGE_OUTPUT/lib/rustlib/$TARGET_TRIPLE/lib\"", "target rustlib"),
    ] {
        let msg = format!("{stage_label} build did not produce {product}");
        push_required_shell_path_dir_check(script, dir_expr, msg.as_str(), RUSTC_STAGE1_BUILD_FAILED_EXIT_CODE);
    }
    push_fmt(script, format_args!("printf '%s\\n' \"{stage_label} products ready\"\n"));
}

pub(super) fn full_source_context_manifest(context: Option<&FullSourceRustExecutionContext>) -> serde_json::Value {
    match context {
        Some(context) => serde_json::json!({
            "ambient_tool_discovery": false,
            "source_policy": "authenticated-offline-only",
            "native_provider_path": context.native_provider_dir.display().to_string(),
            "rust_source_archive_dir": context.rust_source_archive_dir.display().to_string(),
            "host_tool_manifest_digest_blake3": context.host_tools.manifest_digest_blake3,
            "host_tools": context.host_tools.manifest.tools,
            "host_support_inputs": context.host_tools.manifest.support_inputs,
        }),
        None => serde_json::Value::Null,
    }
}

pub(super) fn first_stage_boundary_manifest(
    boundary: &RustSourceProviderFirstStageBoundary,
) -> Result<Vec<u8>, RustSourceProviderError> {
    let patch_plan = first_stage_patch_plan(boundary)?;
    debug_assert!(!boundary.stage_id.is_empty());
    debug_assert!(!boundary.source_ids.is_empty());
    let manifest = serde_json::json!({
        "schema": FIRST_STAGE_PLAN_SCHEMA,
        "route_plan": {
            "path": boundary.route_plan_path.display().to_string(),
            "digest_blake3": &boundary.route_plan_digest_blake3,
            "policy_digest_blake3": &boundary.route_policy_digest_blake3,
        },
        "stage": {
            "id": &boundary.stage_id,
            "kind": boundary.stage_kind,
            "rust_version": &boundary.rust_version,
            "host_triple": &boundary.host_triple,
            "target_triple": &boundary.target_triple,
            "mrustc_target_version": &boundary.mrustc_target_version,
            "source_ids": &boundary.source_ids,
            "expected_outputs": &boundary.expected_outputs,
        },
        "patch_plan": patch_plan,
        "sources": &boundary.sources,
        "full_source_execution": full_source_context_manifest(boundary.full_source_context.as_ref()),
        "paths": {
            "archive_dir": boundary.archive_dir.display().to_string(),
            "source_dir": boundary.source_dir.display().to_string(),
            "build_dir": boundary.build_dir.display().to_string(),
            "output_dir": boundary.output_dir.display().to_string(),
            "script": boundary.script_path.display().to_string(),
            "source_manifest": boundary.sources_manifest_path.display().to_string(),
            "build_manifest": boundary.build_manifest_path.display().to_string(),
            "build_log": boundary.build_log_path.display().to_string(),
            "provider_candidate_dir": boundary.provider_candidate_dir.display().to_string(),
            "provider_candidate_manifest": boundary.provider_candidate_manifest_path.display().to_string(),
            "provider_candidate_smoke_dir": boundary.provider_candidate_smoke_dir.display().to_string(),
            "provider_candidate_smoke_work_dir": boundary.provider_candidate_smoke_work_dir.display().to_string(),
        },
        "blocked_reason": RUST_SOURCE_PROVIDER_BLOCKED_REASON,
    });
    serde_json::to_vec_pretty(&manifest)
        .map_err(|err| RustSourceProviderError::Parse(format!("serialize first stage plan: {err}")))
}
