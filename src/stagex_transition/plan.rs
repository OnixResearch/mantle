#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::path::Path;

use crunch_bootstrap_core::STAGEX_PLAN_SCHEMA_V1;
use crunch_bootstrap_core::STAGEX_SEED_SOURCE_STAGE_ID;
use crunch_bootstrap_core::StagexExecutableAuthorization;
use crunch_bootstrap_core::StagexMaterializationPlan;
use crunch_bootstrap_core::StagexStagePlan;
use crunch_bootstrap_core::validate_stagex_plan;

use super::*;
use crate::protected_exec::PlannedExecutable;

fn push_planned_executable(planned: &mut Vec<PlannedExecutable>, spec: PlannedExecutableSpec<'_>) {
    debug_assert!(!spec.authorization_id.is_empty());
    debug_assert!(!spec.digest_hex.is_empty());
    planned.push(PlannedExecutable {
        authorization_id: spec.authorization_id.to_string(),
        source_stage_id: spec.source_stage_id.to_string(),
        path: spec.path,
        digest_hex: spec.digest_hex.to_string(),
    });
}

pub(super) fn planned_transition_executables(
    scratch_dir: &Path,
    has_source_bundle: bool,
) -> Result<Vec<PlannedExecutable>, StagexTransitionError> {
    debug_assert!(!scratch_dir.as_os_str().is_empty());
    debug_assert!(scratch_dir.is_dir());
    if !has_source_bundle {
        return Ok(Vec::new());
    }
    let stage0_root = scratch_dir.join("stage0-mini");
    let mut planned = Vec::new();
    append_stage0_planned_executables(&mut planned, scratch_dir, &stage0_root);
    append_early_toolchain_planned_executables(&mut planned, scratch_dir);
    append_archive_and_shell_planned_executables(&mut planned, scratch_dir);
    append_musl_selfhost_planned_executables(&mut planned, scratch_dir)?;
    append_gnu_tools_planned_executables(&mut planned, scratch_dir);
    append_parser_bash_binutils_planned_executables(&mut planned, scratch_dir);
    Ok(planned)
}

fn append_stage0_planned_executables(planned: &mut Vec<PlannedExecutable>, scratch_dir: &Path, stage0_root: &Path) {
    debug_assert!(!scratch_dir.as_os_str().is_empty());
    debug_assert!(!stage0_root.as_os_str().is_empty());
    planned.extend(crate::stagex_stage0::planned_stage0_executables(stage0_root).into_iter().map(|entry| {
        PlannedExecutable {
            authorization_id: entry.authorization_id,
            source_stage_id: entry.source_stage_id,
            path: entry.path,
            digest_hex: entry.digest_blake3,
        }
    }));
    planned.extend(crate::stagex_stage0_full::planned_stage0_full_executables(stage0_root).into_iter().map(|entry| {
        PlannedExecutable {
            authorization_id: entry.authorization_id,
            source_stage_id: entry.source_stage_id,
            path: entry.path,
            digest_hex: entry.digest_blake3,
        }
    }));
    planned.extend(additional_mes_stage0_planned_executables(stage0_root));
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:mes-m2-smoke:mes-m2",
        source_stage_id: MES_M2_STAGE_ID,
        path: scratch_dir.join("mes-stage/mes-0.27.1/bin/mes-m2"),
        digest_hex: crate::stagex_mes::MES_M2_BLAKE3,
    });
}

fn append_early_toolchain_planned_executables(planned: &mut Vec<PlannedExecutable>, scratch_dir: &Path) {
    debug_assert!(!scratch_dir.as_os_str().is_empty());
    debug_assert!(scratch_dir.is_dir());
    let tinycc_root = scratch_dir.join("tinycc-stage/runtime");
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:tinycc-runtime-refresh:tcc-mes",
        source_stage_id: TINYCC_MES_STAGE_ID,
        path: tinycc_root.join("tinycc-0.9.26/tcc-mes"),
        digest_hex: crate::stagex_tinycc::TCC_MES_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:tinycc-boot0-smoke:tcc-boot0",
        source_stage_id: TINYCC_BOOT0_STAGE_ID,
        path: tinycc_root.join("tinycc-0.9.26/tcc-boot0"),
        digest_hex: crate::stagex_tinycc::TCC_BOOT0_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:tinycc-final-smoke:tinycc",
        source_stage_id: TINYCC_FINAL_STAGE_ID,
        path: tinycc_root.join("output/bin/tcc"),
        digest_hex: crate::stagex_tinycc::TINYCC_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:tinycc27-smoke:tinycc27",
        source_stage_id: TINYCC27_BUILD_STAGE_ID,
        path: scratch_dir.join("tinycc27-stage/runtime/output/bin/tcc"),
        digest_hex: crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:make-smoke:recipe-runner",
        source_stage_id: MAKE_RECIPE_RUNNER_STAGE_ID,
        path: scratch_dir.join("make-stage/runtime/output/bin/make-recipe-runner"),
        digest_hex: crate::stagex_make::MAKE_RECIPE_RUNNER_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:make-smoke:make",
        source_stage_id: MAKE_BUILD_STAGE_ID,
        path: scratch_dir.join("make-stage/runtime/output/bin/make"),
        digest_hex: crate::stagex_make::MAKE_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:gnu-patch-smoke:patch",
        source_stage_id: GNU_PATCH_BUILD_STAGE_ID,
        path: scratch_dir.join("gnu-patch-stage/runtime/output/bin/patch"),
        digest_hex: crate::stagex_gnu_patch::GNU_PATCH_FINAL_BLAKE3,
    });
}

fn append_archive_and_shell_planned_executables(planned: &mut Vec<PlannedExecutable>, scratch_dir: &Path) {
    debug_assert!(!scratch_dir.as_os_str().is_empty());
    debug_assert!(scratch_dir.is_dir());
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:gzip-generator-execution:makecrc",
        source_stage_id: GZIP_GENERATOR_BUILD_STAGE_ID,
        path: scratch_dir.join("gzip-stage/runtime/generated/bin/makecrc"),
        digest_hex: crate::stagex_gzip::GZIP_MAKECRC_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:gzip-smoke:gzip",
        source_stage_id: GZIP_BUILD_STAGE_ID,
        path: scratch_dir.join("gzip-stage/runtime/output/bin/gzip"),
        digest_hex: crate::stagex_gzip::GZIP_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:gzip-smoke:gunzip",
        source_stage_id: GZIP_BUILD_STAGE_ID,
        path: scratch_dir.join("gzip-stage/runtime/output/bin/gunzip"),
        digest_hex: crate::stagex_gzip::GZIP_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:tar-smoke:tar",
        source_stage_id: TAR_BUILD_STAGE_ID,
        path: scratch_dir.join("tar-stage/runtime/output/bin/tar"),
        digest_hex: crate::stagex_tar::TAR_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:sed-smoke:sed",
        source_stage_id: SED_BUILD_STAGE_ID,
        path: scratch_dir.join("sed-stage/runtime/output/bin/sed"),
        digest_hex: crate::stagex_sed::SED_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:bzip2-smoke:bzip2",
        source_stage_id: BZIP2_BUILD_STAGE_ID,
        path: scratch_dir.join("bzip2-stage/runtime/output/bin/bzip2"),
        digest_hex: crate::stagex_bzip2::BZIP2_FINAL_BLAKE3,
    });
    for (name, digest) in coreutils_smoke_executables() {
        push_planned_executable(planned, PlannedExecutableSpec {
            authorization_id: &format!("exec:coreutils-smoke:{name}"),
            source_stage_id: COREUTILS_BUILD_STAGE_ID,
            path: scratch_dir.join(format!("coreutils-stage/runtime/output/bin/{name}")),
            digest_hex: digest,
        });
    }
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:oyacc-smoke:yacc",
        source_stage_id: OYACC_BUILD_STAGE_ID,
        path: scratch_dir.join("oyacc-stage/runtime/output/bin/yacc"),
        digest_hex: crate::stagex_oyacc::OYACC_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:bash-smoke:bash",
        source_stage_id: BASH_BUILD_STAGE_ID,
        path: scratch_dir.join("bash-stage/runtime/output/bin/bash"),
        digest_hex: crate::stagex_bash::BASH_FINAL_BLAKE3,
    });
}

fn append_musl_selfhost_planned_executables(
    planned: &mut Vec<PlannedExecutable>,
    scratch_dir: &Path,
) -> Result<(), StagexTransitionError> {
    debug_assert!(!scratch_dir.as_os_str().is_empty());
    debug_assert!(scratch_dir.is_dir());
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:tcc-musl-prep-smoke:tcc",
        source_stage_id: TCC_MUSL_PREP_BUILD_STAGE_ID,
        path: scratch_dir.join("tcc-musl-prep-stage/runtime/output/bin/tcc-musl-prep"),
        digest_hex: crate::stagex_tcc_musl_prep::TCC_MUSL_PREP_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:tcc-musl-smoke:tcc",
        source_stage_id: TCC_MUSL_BUILD_STAGE_ID,
        path: scratch_dir.join("tcc-musl-stage/runtime/output/bin/tcc-0.9.27-musl"),
        digest_hex: crate::stagex_tcc_musl::TCC_MUSL_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:tcc-musl-v2-materialization:tinycc26",
        source_stage_id: TINYCC_FINAL_STAGE_ID,
        path: scratch_dir.join("tinycc-stage/runtime/output/bin/tcc-0.9.26"),
        digest_hex: crate::stagex_tinycc::TINYCC_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:tcc-musl-v2-smoke:tcc",
        source_stage_id: TCC_MUSL_V2_BUILD_STAGE_ID,
        path: scratch_dir.join("tcc-musl-v2-stage/runtime/output/bin/tcc-0.9.27-musl-v2"),
        digest_hex: crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:tcc-musl-v2-execution:positive",
        source_stage_id: TCC_MUSL_V2_SMOKE_STAGE_ID,
        path: scratch_dir.join("tcc-musl-v2-stage/runtime/smoke/variadic-positive"),
        digest_hex: crate::stagex_tcc_musl_v2::POSITIVE_BINARY_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:tcc-musl-selfhost-smoke:tcc",
        source_stage_id: TCC_SELFHOST_BUILD_STAGE_ID,
        path: scratch_dir.join("tcc-musl-selfhost-stage/runtime/output/bin/tcc-0.9.27-musl-selfhost"),
        digest_hex: crate::stagex_tcc_selfhost::COMPILER_BLAKE3,
    });
    let native_smoke_digest = crate::stagex_musl_native::EXPECTED_OUTPUTS
        .iter()
        .find(|output| output.artifact_id == "musl-native-smoke-binary")
        .ok_or_else(|| StagexTransitionError::InvalidInput("missing native musl smoke identity".to_string()))?
        .digest_blake3;
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:musl-native-execution:binary",
        source_stage_id: MUSL_NATIVE_SMOKE_STAGE_ID,
        path: scratch_dir.join("musl-native-stage/runtime/smoke/native-musl-smoke"),
        digest_hex: native_smoke_digest,
    });
    Ok(())
}

fn append_gnu_tools_planned_executables(planned: &mut Vec<PlannedExecutable>, scratch_dir: &Path) {
    debug_assert!(!scratch_dir.as_os_str().is_empty());
    debug_assert!(scratch_dir.is_dir());
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:m4-smoke:m4",
        source_stage_id: M4_BUILD_STAGE_ID,
        path: scratch_dir.join("m4-stage/runtime/output/bin/m4"),
        digest_hex: crate::stagex_m4::M4_FINAL_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:diffutils-smoke:diff",
        source_stage_id: DIFFUTILS_BUILD_STAGE_ID,
        path: scratch_dir.join("diffutils-stage/runtime/output/bin/diff"),
        digest_hex: crate::stagex_diffutils::DIFFUTILS_DIFF_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:diffutils-smoke:cmp",
        source_stage_id: DIFFUTILS_BUILD_STAGE_ID,
        path: scratch_dir.join("diffutils-stage/runtime/output/bin/cmp"),
        digest_hex: crate::stagex_diffutils::DIFFUTILS_CMP_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:grep-smoke:grep",
        source_stage_id: GREP_BUILD_STAGE_ID,
        path: scratch_dir.join("grep-stage/runtime/output/bin/grep"),
        digest_hex: crate::stagex_grep::GREP_RUNNER_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:gawk-smoke:gawk",
        source_stage_id: GAWK_BUILD_STAGE_ID,
        path: scratch_dir.join("gawk-stage/runtime/output/bin/gawk"),
        digest_hex: crate::stagex_gawk::GAWK_BINARY_BLAKE3,
    });
}

fn append_parser_bash_binutils_planned_executables(planned: &mut Vec<PlannedExecutable>, scratch_dir: &Path) {
    debug_assert!(!scratch_dir.as_os_str().is_empty());
    debug_assert!(scratch_dir.is_dir());
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:bison-smoke:bison",
        source_stage_id: BISON_BUILD_STAGE_ID,
        path: scratch_dir.join("bison-stage/runtime/output/bin/bison"),
        digest_hex: crate::stagex_bison::BISON_BINARY_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:flex-smoke:flex",
        source_stage_id: FLEX_BUILD_STAGE_ID,
        path: scratch_dir.join("flex-stage/runtime/output/bin/flex"),
        digest_hex: crate::stagex_flex::FLEX_BINARY_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:flex-smoke:libfl-consumer",
        source_stage_id: FLEX_BUILD_STAGE_ID,
        path: scratch_dir.join("flex-stage/runtime/libfl-consumer"),
        digest_hex: crate::stagex_flex::FLEX_LIBFL_CONSUMER_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:bash-full-generator-execution:mkbuiltins",
        source_stage_id: BASH_FULL_GENERATOR_BUILD_STAGE_ID,
        path: scratch_dir.join("bash-full-stage/runtime/bash-2.05b-full/builtins/stagex-full-mkbuiltins"),
        digest_hex: crate::stagex_bash_full::BASH_FULL_GENERATOR_BLAKE3,
    });
    push_planned_executable(planned, PlannedExecutableSpec {
        authorization_id: "exec:bash-full-smoke:bash-full",
        source_stage_id: BASH_FULL_BUILD_STAGE_ID,
        path: scratch_dir.join("bash-full-stage/runtime/output/bin/bash-full"),
        digest_hex: crate::stagex_bash_full::BASH_FULL_BINARY_BLAKE3,
    });
    planned.extend(planned_binutils_executables(&scratch_dir.join("binutils-stage/runtime")));
    let binutils_predecessors = additional_planned_binutils_predecessor_executables(scratch_dir, planned);
    planned.extend(binutils_predecessors);
}

pub(super) fn build_transition_plan(
    manifest_authority: &TransitionManifestAuthority,
    staged: &StagedTransitionPaths,
    source_state_digest_blake3: &str,
    include_stage0_mini: bool,
) -> Result<StagexMaterializationPlan, StagexTransitionError> {
    let mut stages = vec![
        transition_stage_plan(
            HEX0_REPRODUCTION_STAGE_ID,
            &[],
            &["hex0-source"],
            &[],
            &["hex0-reproduced"],
            authorization("exec:hex0-seed", &staged.seed, STAGEX_SEED_SOURCE_STAGE_ID, HEX0_SEED_BLAKE3),
        ),
        transition_stage_plan(
            KAEM_MATERIALIZATION_STAGE_ID,
            &[HEX0_REPRODUCTION_STAGE_ID],
            &["kaem-minimal-source"],
            &["hex0-reproduced"],
            &["kaem-0"],
            authorization(
                "exec:hex0-reproduced",
                &staged.reproduced_hex0,
                HEX0_REPRODUCTION_STAGE_ID,
                HEX0_SEED_BLAKE3,
            ),
        ),
        transition_stage_plan(
            KAEM_SMOKE_STAGE_ID,
            &[KAEM_MATERIALIZATION_STAGE_ID],
            &["kaem-smoke-script"],
            &["kaem-0"],
            &["kaem-smoke-observation"],
            authorization("exec:kaem-0", &staged.kaem, KAEM_MATERIALIZATION_STAGE_ID, KAEM_OUTPUT_BLAKE3),
        ),
    ];
    if include_stage0_mini {
        let stage0_root = staged.seed.parent().expect("staged seed has parent").join("stage0-mini");
        stages.extend(stage0_mini_stage_plans(&stage0_root));
        stages.extend(stage0_full_stage_plans(&stage0_root));
        let mes_root = staged.seed.parent().expect("staged seed has parent").join("mes-stage/mes-0.27.1");
        stages.extend(mes_m2_stage_plans(&stage0_root, &mes_root));
        stages.extend(mes_runtime_stage_plans(&stage0_root, &mes_root));
        let tinycc_root = staged.seed.parent().expect("staged seed has parent").join("tinycc-stage/runtime");
        stages.extend(tinycc_stage_plans(&stage0_root, &mes_root, &tinycc_root));
        let tinycc27_root = staged.seed.parent().expect("staged seed has parent").join("tinycc27-stage/runtime");
        stages.extend(tinycc27_stage_plans(&tinycc_root, &tinycc27_root));
        let make_root = staged.seed.parent().expect("staged seed has parent").join("make-stage/runtime");
        stages.extend(make_stage_plans(&tinycc27_root, &make_root));
        let patch_root = staged.seed.parent().expect("staged seed has parent").join("gnu-patch-stage/runtime");
        stages.extend(gnu_patch_stage_plans(&tinycc27_root, &patch_root));
        let gzip_root = staged.seed.parent().expect("staged seed has parent").join("gzip-stage/runtime");
        stages.extend(gzip_stage_plans(&tinycc27_root, &gzip_root));
        let tar_root = staged.seed.parent().expect("staged seed has parent").join("tar-stage/runtime");
        stages.extend(tar_stage_plans(&tinycc27_root, &tar_root));
        let sed_root = staged.seed.parent().expect("staged seed has parent").join("sed-stage/runtime");
        stages.extend(sed_stage_plans(&tinycc27_root, &sed_root));
        let bzip2_root = staged.seed.parent().expect("staged seed has parent").join("bzip2-stage/runtime");
        stages.extend(bzip2_stage_plans(&tinycc27_root, &sed_root, &bzip2_root));
        let coreutils_root = staged.seed.parent().expect("staged seed has parent").join("coreutils-stage/runtime");
        stages.extend(coreutils_stage_plans(&tinycc27_root, &patch_root, &coreutils_root));
        let oyacc_root = staged.seed.parent().expect("staged seed has parent").join("oyacc-stage/runtime");
        stages.extend(oyacc_stage_plans(&tinycc27_root, &patch_root, &oyacc_root));
        let bash_root = staged.seed.parent().expect("staged seed has parent").join("bash-stage/runtime");
        stages.extend(bash_stage_plans(&tinycc27_root, &bash_root));
        let tcc_musl_prep_root =
            staged.seed.parent().expect("staged seed has parent").join("tcc-musl-prep-stage/runtime");
        stages.extend(tcc_musl_prep_stage_plans(&tinycc27_root, &tcc_musl_prep_root));
        stages.extend(musl_stage_plans(&tcc_musl_prep_root));
        let tcc_musl_root = staged.seed.parent().expect("staged seed has parent").join("tcc-musl-stage/runtime");
        stages.extend(tcc_musl_stage_plans(&tcc_musl_prep_root, &tcc_musl_root));
        stages.extend(musl_pass2_stage_plans(&tcc_musl_root));
        let tinycc_root = staged.seed.parent().expect("staged seed has parent").join("tinycc-stage/runtime");
        let tcc_musl_v2_root = staged.seed.parent().expect("staged seed has parent").join("tcc-musl-v2-stage/runtime");
        stages.extend(tcc_musl_v2_stage_plans(&tinycc_root, &tcc_musl_v2_root));
        let tcc_selfhost_root =
            staged.seed.parent().expect("staged seed has parent").join("tcc-musl-selfhost-stage/runtime");
        stages.extend(tcc_selfhost_stage_plans(&tinycc_root, &tcc_musl_v2_root, &tcc_selfhost_root));
        let musl_native_root = staged.seed.parent().expect("staged seed has parent").join("musl-native-stage/runtime");
        stages.extend(musl_native_stage_plans(&tcc_musl_v2_root, &tcc_selfhost_root, &musl_native_root));
        let m4_root = staged.seed.parent().expect("staged seed has parent").join("m4-stage/runtime");
        stages.extend(m4_stage_plans(&tcc_musl_v2_root, &musl_native_root, &m4_root));
        let diffutils_root = staged.seed.parent().expect("staged seed has parent").join("diffutils-stage/runtime");
        stages.extend(diffutils_stage_plans(&tcc_musl_v2_root, &musl_native_root, &diffutils_root));
        let grep_root = staged.seed.parent().expect("staged seed has parent").join("grep-stage/runtime");
        stages.extend(grep_stage_plans(&tcc_musl_v2_root, &musl_native_root, &grep_root));
        let gawk_root = staged.seed.parent().expect("staged seed has parent").join("gawk-stage/runtime");
        stages.extend(gawk_stage_plans(&tcc_musl_v2_root, &musl_native_root, &gawk_root));
        let bison_root = staged.seed.parent().expect("staged seed has parent").join("bison-stage/runtime");
        let m4_root = staged.seed.parent().expect("staged seed has parent").join("m4-stage/runtime");
        stages.extend(bison_stage_plans(&tcc_musl_v2_root, &musl_native_root, &m4_root, &bison_root));
        let flex_root = staged.seed.parent().expect("staged seed has parent").join("flex-stage/runtime");
        stages.extend(flex_stage_plans(&tcc_musl_v2_root, &musl_native_root, &m4_root, &flex_root));
        let bash_full_root = staged.seed.parent().expect("staged seed has parent").join("bash-full-stage/runtime");
        stages.extend(bash_full_stage_plans(
            &tcc_musl_v2_root,
            &musl_native_root,
            &make_root,
            &bash_root,
            &bash_full_root,
        ));
        let transition_root = staged.seed.parent().expect("staged seed has parent");
        stages.extend(binutils_stage_plans(transition_root));
    }
    let stage_count_max = if include_stage0_mini {
        TRANSITION_WITH_STAGE0_STAGE_COUNT_MAX
    } else {
        TRANSITION_STAGE_COUNT_MAX
    };
    let plan = StagexMaterializationPlan {
        schema_version: STAGEX_PLAN_SCHEMA_V1.to_string(),
        lineage_manifest_digest_blake3: manifest_authority.digest_blake3.clone(),
        source_state_digest_blake3: source_state_digest_blake3.to_string(),
        protected_transition_stage_id: HEX0_REPRODUCTION_STAGE_ID.to_string(),
        environment_assumption_ids: vec!["linux-kernel".to_string(), "mantle-orchestrator".to_string()],
        stage_count_max,
        stages,
    };
    let validation = validate_stagex_plan(&plan);
    if validation.is_valid() {
        return Ok(plan);
    }
    Err(StagexTransitionError::Plan(validation.errors.into_iter().map(|error| error.to_string()).collect()))
}

fn tinycc_stage_plans(stage0_root: &Path, mes_root: &Path, tinycc_root: &Path) -> Vec<StagexStagePlan> {
    let tcc_mes = tinycc_root.join("tinycc-0.9.26/tcc-mes");
    let boot0 = tinycc_root.join("tinycc-0.9.26/tcc-boot0");
    let final_tcc = tinycc_root.join("output/bin/tcc");
    vec![
        mes_stage_plan(
            TINYCC_MES_STAGE_ID,
            &[
                MES_RUNTIME_STAGE_ID,
                MES_M2_STAGE_ID,
                "stage0-m1",
                "stage0-hex2",
                "stage0-full-blood-elf",
            ],
            &["tinycc-0.9.26-source", "tinycc-mes-0.27.1-source"],
            &[
                "mes-m2",
                "mescc-entrypoint",
                "mes-libc-tcc",
                "stage0-m1",
                "stage0-hex2",
                "stage0-full-blood-elf",
            ],
            &["tcc-mes-assembly".to_string(), "tcc-mes".to_string()],
            vec![
                mes_m2_authorization(TINYCC_MES_STAGE_ID, mes_root),
                stage0_authorization(TINYCC_MES_STAGE_ID, stage0_root, "stage0-m1"),
                stage0_authorization(TINYCC_MES_STAGE_ID, stage0_root, "stage0-hex2"),
                stage0_full_authorization(TINYCC_MES_STAGE_ID, stage0_root, "stage0-full-blood-elf"),
            ],
        ),
        mes_stage_plan(
            TINYCC_RUNTIME_STAGE_ID,
            &[TINYCC_MES_STAGE_ID, MES_RUNTIME_STAGE_ID],
            &[],
            &["tcc-mes", "mes-crt1", "mes-libc-tcc"],
            &[
                "tinycc-crt1".to_string(),
                "tinycc-libc".to_string(),
                "tinycc-libtcc1".to_string(),
                "tinycc-libgetopt".to_string(),
            ],
            vec![authorization(
                "exec:tinycc-runtime-refresh:tcc-mes",
                &tcc_mes,
                TINYCC_MES_STAGE_ID,
                crate::stagex_tinycc::TCC_MES_BLAKE3,
            )],
        ),
        mes_stage_plan(
            TINYCC_BOOT0_STAGE_ID,
            &[TINYCC_RUNTIME_STAGE_ID, TINYCC_MES_STAGE_ID],
            &[],
            &["tcc-mes", "tinycc-crt1", "tinycc-libc", "tinycc-libtcc1"],
            &["tcc-boot0".to_string()],
            vec![authorization(
                "exec:tinycc-boot0-materialization:tcc-mes",
                &tcc_mes,
                TINYCC_MES_STAGE_ID,
                crate::stagex_tinycc::TCC_MES_BLAKE3,
            )],
        ),
        mes_stage_plan(
            TINYCC_BOOT0_SMOKE_STAGE_ID,
            &[TINYCC_BOOT0_STAGE_ID],
            &[],
            &["tcc-boot0"],
            &["tcc-boot0-smoke-observation".to_string()],
            vec![authorization(
                "exec:tinycc-boot0-smoke:tcc-boot0",
                &boot0,
                TINYCC_BOOT0_STAGE_ID,
                crate::stagex_tinycc::TCC_BOOT0_BLAKE3,
            )],
        ),
        mes_stage_plan(
            TINYCC_FINAL_STAGE_ID,
            &[
                TINYCC_BOOT0_SMOKE_STAGE_ID,
                TINYCC_MES_STAGE_ID,
                MES_M2_STAGE_ID,
                "stage0-m1",
                "stage0-hex2",
                "stage0-full-blood-elf",
            ],
            &[],
            &[
                "tcc-boot0-smoke-observation",
                "mes-m2",
                "tcc-mes",
                "stage0-m1",
                "stage0-hex2",
                "stage0-full-blood-elf",
            ],
            &["tcc-final-assembly".to_string(), "tinycc-0.9.26".to_string()],
            vec![
                mes_m2_authorization(TINYCC_FINAL_STAGE_ID, mes_root),
                stage0_authorization(TINYCC_FINAL_STAGE_ID, stage0_root, "stage0-m1"),
                stage0_authorization(TINYCC_FINAL_STAGE_ID, stage0_root, "stage0-hex2"),
                stage0_full_authorization(TINYCC_FINAL_STAGE_ID, stage0_root, "stage0-full-blood-elf"),
            ],
        ),
        mes_stage_plan(
            TINYCC_FINAL_SMOKE_STAGE_ID,
            &[TINYCC_FINAL_STAGE_ID],
            &[],
            &["tinycc-0.9.26"],
            &["tinycc-final-smoke-observation".to_string()],
            vec![authorization(
                "exec:tinycc-final-smoke:tinycc",
                &final_tcc,
                TINYCC_FINAL_STAGE_ID,
                crate::stagex_tinycc::TINYCC_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn tinycc27_stage_plans(tinycc_root: &Path, tinycc27_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc26 = tinycc_root.join("output/bin/tcc");
    let tinycc27 = tinycc27_root.join("output/bin/tcc");
    vec![
        mes_stage_plan(
            TINYCC27_RUNTIME_STAGE_ID,
            &[
                TINYCC_FINAL_SMOKE_STAGE_ID,
                TINYCC_FINAL_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[
                crate::stagex_tinycc27::TINYCC27_SOURCE_ARTIFACT_ID,
                "tinycc-mes-0.27.1-source",
            ],
            &[
                "tinycc-0.9.26",
                "tinycc-crt1",
                "tinycc-libc",
                "tinycc-libtcc1",
                "tinycc-libgetopt",
            ],
            &["tinycc27-va-list".to_string(), "tinycc27-libc".to_string()],
            vec![authorization(
                "exec:tinycc27-runtime-refresh:tinycc26",
                &tinycc26,
                TINYCC_FINAL_STAGE_ID,
                crate::stagex_tinycc::TINYCC_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            TINYCC27_BUILD_STAGE_ID,
            &[
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_FINAL_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[crate::stagex_tinycc27::TINYCC27_SOURCE_ARTIFACT_ID],
            &["tinycc-0.9.26", "tinycc27-va-list", "tinycc27-libc", "tinycc-libtcc1"],
            &["tinycc-0.9.27".to_string(), "tinycc27-alias".to_string()],
            vec![authorization(
                "exec:tinycc27-materialization:tinycc26",
                &tinycc26,
                TINYCC_FINAL_STAGE_ID,
                crate::stagex_tinycc::TINYCC_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            TINYCC27_SMOKE_STAGE_ID,
            &[TINYCC27_BUILD_STAGE_ID],
            &[],
            &["tinycc-0.9.27"],
            &[
                "tinycc27-positive-object".to_string(),
                "tinycc27-version-observation".to_string(),
                "tinycc27-negative-observation".to_string(),
            ],
            vec![authorization(
                "exec:tinycc27-smoke:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn make_stage_plans(tinycc27_root: &Path, make_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc27 = tinycc27_root.join("output/bin/tcc");
    let recipe_runner = make_root.join("output/bin/make-recipe-runner");
    let make = make_root.join("output/bin/make");
    vec![
        mes_stage_plan(
            MAKE_RECIPE_RUNNER_STAGE_ID,
            &[
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[crate::stagex_make::MAKE_RECIPE_RUNNER_SOURCE_ARTIFACT_ID],
            &["tinycc-0.9.27", "tinycc27-libc", "tinycc-crt1", "tinycc-libtcc1"],
            &["make-recipe-runner".to_string()],
            vec![authorization(
                "exec:make-recipe-runner-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            MAKE_BUILD_STAGE_ID,
            &[
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[crate::stagex_make::MAKE_SOURCE_ARTIFACT_ID],
            &["tinycc-0.9.27", "tinycc27-libc", "tinycc-crt1", "tinycc-libtcc1"],
            &["make-3.82".to_string()],
            vec![authorization(
                "exec:make-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            MAKE_SMOKE_STAGE_ID,
            &[MAKE_BUILD_STAGE_ID, MAKE_RECIPE_RUNNER_STAGE_ID],
            &[],
            &["make-3.82", "make-recipe-runner"],
            &[
                "make-recipe-smoke".to_string(),
                "make-version-observation".to_string(),
                "make-malformed-observation".to_string(),
            ],
            vec![
                authorization(
                    "exec:make-smoke:make",
                    &make,
                    MAKE_BUILD_STAGE_ID,
                    crate::stagex_make::MAKE_FINAL_BLAKE3,
                ),
                authorization(
                    "exec:make-smoke:recipe-runner",
                    &recipe_runner,
                    MAKE_RECIPE_RUNNER_STAGE_ID,
                    crate::stagex_make::MAKE_RECIPE_RUNNER_BLAKE3,
                ),
            ],
        ),
    ]
}

fn gnu_patch_stage_plans(tinycc27_root: &Path, patch_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc27 = tinycc27_root.join("output/bin/tcc");
    let patch = patch_root.join("output/bin/patch");
    vec![
        mes_stage_plan(
            GNU_PATCH_BUILD_STAGE_ID,
            &[
                MAKE_SMOKE_STAGE_ID,
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[crate::stagex_gnu_patch::GNU_PATCH_SOURCE_ARTIFACT_ID],
            &[
                "tinycc-0.9.27",
                "tinycc27-libc",
                "tinycc-crt1",
                "tinycc-libtcc1",
                "make-recipe-smoke",
            ],
            &["gnu-patch-2.5.9".to_string()],
            vec![authorization(
                "exec:gnu-patch-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            GNU_PATCH_SMOKE_STAGE_ID,
            &[GNU_PATCH_BUILD_STAGE_ID],
            &[],
            &["gnu-patch-2.5.9"],
            &[
                "gnu-patch-smoke".to_string(),
                "gnu-patch-version-observation".to_string(),
                "gnu-patch-negative-observation".to_string(),
            ],
            vec![authorization(
                "exec:gnu-patch-smoke:patch",
                &patch,
                GNU_PATCH_BUILD_STAGE_ID,
                crate::stagex_gnu_patch::GNU_PATCH_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn gzip_stage_plans(tinycc27_root: &Path, gzip_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc27 = tinycc27_root.join("output/bin/tcc");
    let makecrc = gzip_root.join("generated/bin/makecrc");
    let gzip = gzip_root.join("output/bin/gzip");
    let gunzip = gzip_root.join("output/bin/gunzip");
    vec![
        mes_stage_plan(
            GZIP_GENERATOR_BUILD_STAGE_ID,
            &[
                GNU_PATCH_SMOKE_STAGE_ID,
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[crate::stagex_gzip::GZIP_MAKECRC_SOURCE_ARTIFACT_ID],
            &[
                "tinycc-0.9.27",
                "tinycc27-libc",
                "tinycc-crt1",
                "tinycc-libtcc1",
                "gnu-patch-smoke",
            ],
            &["gzip-makecrc".to_string()],
            vec![authorization(
                "exec:gzip-generator-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            GZIP_GENERATOR_RUN_STAGE_ID,
            &[GZIP_GENERATOR_BUILD_STAGE_ID],
            &[],
            &["gzip-makecrc"],
            &["gzip-crc-table".to_string()],
            vec![authorization(
                "exec:gzip-generator-execution:makecrc",
                &makecrc,
                GZIP_GENERATOR_BUILD_STAGE_ID,
                crate::stagex_gzip::GZIP_MAKECRC_BLAKE3,
            )],
        ),
        mes_stage_plan(
            GZIP_BUILD_STAGE_ID,
            &[
                GZIP_GENERATOR_RUN_STAGE_ID,
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[crate::stagex_gzip::GZIP_SOURCE_ARTIFACT_ID],
            &[
                "tinycc-0.9.27",
                "tinycc27-libc",
                "tinycc-crt1",
                "tinycc-libtcc1",
                "gzip-crc-table",
            ],
            &["gzip-1.2.4".to_string(), "gunzip-1.2.4".to_string()],
            vec![authorization(
                "exec:gzip-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            GZIP_SMOKE_STAGE_ID,
            &[GZIP_BUILD_STAGE_ID],
            &[],
            &["gzip-1.2.4", "gunzip-1.2.4"],
            &[
                "gzip-smoke".to_string(),
                "gzip-help-observation".to_string(),
                "gzip-negative-observation".to_string(),
            ],
            vec![
                authorization(
                    "exec:gzip-smoke:gzip",
                    &gzip,
                    GZIP_BUILD_STAGE_ID,
                    crate::stagex_gzip::GZIP_FINAL_BLAKE3,
                ),
                authorization(
                    "exec:gzip-smoke:gunzip",
                    &gunzip,
                    GZIP_BUILD_STAGE_ID,
                    crate::stagex_gzip::GZIP_FINAL_BLAKE3,
                ),
            ],
        ),
    ]
}

fn bzip2_stage_plans(tinycc27_root: &Path, sed_root: &Path, bzip2_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc27 = tinycc27_root.join("output/bin/tcc");
    let sed = sed_root.join("output/bin/sed");
    let bzip2 = bzip2_root.join("output/bin/bzip2");
    vec![
        mes_stage_plan(
            BZIP2_REWRITE_STAGE_ID,
            &[SED_BUILD_STAGE_ID, SED_SMOKE_STAGE_ID],
            &[
                crate::stagex_bzip2::BZIP2_SOURCE_ARTIFACT_ID,
                crate::stagex_bzip2::BZIP2_UTIME_SOURCE_ARTIFACT_ID,
            ],
            &["sed-4.0.9", "sed-smoke"],
            &["bzip2-configured-source".to_string()],
            vec![authorization(
                "exec:bzip2-source-rewrite:sed",
                &sed,
                SED_BUILD_STAGE_ID,
                crate::stagex_sed::SED_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            BZIP2_BUILD_STAGE_ID,
            &[
                BZIP2_REWRITE_STAGE_ID,
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[],
            &[
                "bzip2-configured-source",
                "tinycc-0.9.27",
                "tinycc27-libc",
                "tinycc-crt1",
                "tinycc-libtcc1",
            ],
            &["bzip2-1.0.8".to_string(), "bzip2recover-1.0.8".to_string()],
            vec![authorization(
                "exec:bzip2-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            BZIP2_SMOKE_STAGE_ID,
            &[BZIP2_BUILD_STAGE_ID],
            &[],
            &["bzip2-1.0.8"],
            &[
                "bzip2-smoke".to_string(),
                "bzip2-help-observation".to_string(),
                "bzip2-negative-observation".to_string(),
            ],
            vec![authorization(
                "exec:bzip2-smoke:bzip2",
                &bzip2,
                BZIP2_BUILD_STAGE_ID,
                crate::stagex_bzip2::BZIP2_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn oyacc_stage_plans(tinycc27_root: &Path, patch_root: &Path, oyacc_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc27 = tinycc27_root.join("output/bin/tcc");
    let patch = patch_root.join("output/bin/patch");
    let yacc = oyacc_root.join("output/bin/yacc");
    vec![
        mes_stage_plan(
            OYACC_PATCH_STAGE_ID,
            &[
                COREUTILS_BUILD_STAGE_ID,
                COREUTILS_SMOKE_STAGE_ID,
                GNU_PATCH_BUILD_STAGE_ID,
            ],
            &[
                "oyacc-6.6-source",
                "oyacc-smoke-grammar-source",
                "oyacc-malformed-grammar-source",
                "oyacc-empty-config-source",
                "oyacc-meslibc-patch-source",
                "oyacc-tcc-patch-source",
            ],
            &["gnu-patch-2.5.9", "coreutils-smoke"],
            &["oyacc-configured-source".to_string()],
            vec![authorization(
                "exec:oyacc-source-patch:patch",
                &patch,
                GNU_PATCH_BUILD_STAGE_ID,
                crate::stagex_gnu_patch::GNU_PATCH_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            OYACC_BUILD_STAGE_ID,
            &[
                OYACC_PATCH_STAGE_ID,
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[],
            &[
                "oyacc-configured-source",
                "tinycc-0.9.27",
                "tinycc27-libc",
                "tinycc-crt1",
                "tinycc-libtcc1",
            ],
            &["oyacc-6.6".to_string()],
            vec![authorization(
                "exec:oyacc-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            OYACC_SMOKE_STAGE_ID,
            &[OYACC_BUILD_STAGE_ID],
            &[],
            &["oyacc-6.6"],
            &[
                "oyacc-smoke-output".to_string(),
                "oyacc-negative-observation".to_string(),
            ],
            vec![authorization(
                "exec:oyacc-smoke:yacc",
                &yacc,
                OYACC_BUILD_STAGE_ID,
                crate::stagex_oyacc::OYACC_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn tcc_musl_v2_stage_plans(tinycc_root: &Path, v2_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc = tinycc_root.join("output/bin/tcc-0.9.26");
    let compiler = v2_root.join("output/bin/tcc-0.9.27-musl-v2");
    let positive = v2_root.join("smoke/variadic-positive");
    vec![
        mes_stage_plan(
            TCC_MUSL_V2_BUILD_STAGE_ID,
            &[
                TINYCC_FINAL_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
                TCC_MUSL_PREP_BUILD_STAGE_ID,
                MUSL_PASS2_BUILD_STAGE_ID,
            ],
            &[
                "tinycc-0.9.27-source",
                "tinycc-0.9.27-stagex-patch",
                "tcc-musl-v2-recipe-source",
                "tcc-musl-v2-stdarg-runtime-source",
            ],
            &[
                "tinycc-0.9.26",
                "tinycc-libtcc1",
                "tcc-musl-prep-libtcc1",
                "musl-pass2-libc",
                "musl-pass2-crt1",
                "musl-pass2-headers",
            ],
            &[
                "tcc-musl-v2-configured-source".to_string(),
                "tcc-musl-v2".to_string(),
                "tcc-musl-v2-alias".to_string(),
                "tcc-musl-v2-libtcc1".to_string(),
                "tcc-musl-v2-source-tree".to_string(),
                "tcc-musl-v2-header-tree".to_string(),
            ],
            vec![authorization(
                "exec:tcc-musl-v2-materialization:tinycc26",
                &tinycc,
                TINYCC_FINAL_STAGE_ID,
                crate::stagex_tinycc::TINYCC_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            TCC_MUSL_V2_SMOKE_STAGE_ID,
            &[TCC_MUSL_V2_BUILD_STAGE_ID, MUSL_PASS2_BUILD_STAGE_ID],
            &[],
            &[
                "tcc-musl-v2",
                "tcc-musl-v2-libtcc1",
                "musl-pass2-libc",
                "musl-pass2-crt1",
                "musl-pass2-headers",
            ],
            &[
                "tcc-musl-v2-positive-object".to_string(),
                "tcc-musl-v2-positive-binary".to_string(),
                "tcc-musl-v2-negative-observation".to_string(),
            ],
            vec![authorization(
                "exec:tcc-musl-v2-smoke:tcc",
                &compiler,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            )],
        ),
        mes_stage_plan(
            TCC_MUSL_V2_EXECUTION_STAGE_ID,
            &[TCC_MUSL_V2_SMOKE_STAGE_ID],
            &[],
            &["tcc-musl-v2-positive-binary"],
            &["tcc-musl-v2-positive-execution".to_string()],
            vec![authorization(
                "exec:tcc-musl-v2-execution:positive",
                &positive,
                TCC_MUSL_V2_SMOKE_STAGE_ID,
                crate::stagex_tcc_musl_v2::POSITIVE_BINARY_BLAKE3,
            )],
        ),
    ]
}

fn tcc_selfhost_stage_plans(tinycc_root: &Path, v2_root: &Path, selfhost_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc = tinycc_root.join("output/bin/tcc-0.9.26");
    let v2 = v2_root.join("output/bin/tcc-0.9.27-musl-v2");
    let selfhost = selfhost_root.join("output/bin/tcc-0.9.27-musl-selfhost");
    vec![
        mes_stage_plan(
            TCC_SELFHOST_BUILD_STAGE_ID,
            &[
                TCC_MUSL_V2_BUILD_STAGE_ID,
                TCC_MUSL_V2_SMOKE_STAGE_ID,
                TCC_MUSL_V2_EXECUTION_STAGE_ID,
                TINYCC_FINAL_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
                MUSL_PASS2_BUILD_STAGE_ID,
                MUSL_PASS2_SMOKE_STAGE_ID,
            ],
            &["tcc-musl-selfhost-recipe-source"],
            &[
                "tcc-musl-v2",
                "tcc-musl-v2-source-tree",
                "tinycc-0.9.26",
                "tinycc-libc",
                "tinycc-libtcc1",
                "musl-pass2-libc",
            ],
            &[
                "tcc-musl-selfhost".to_string(),
                "tcc-musl-selfhost-alias".to_string(),
                "tcc-musl-selfhost-libtcc".to_string(),
                "tcc-musl-selfhost-main-object".to_string(),
                "tcc-musl-selfhost-patched-source".to_string(),
                "tcc-musl-selfhost-object-tree".to_string(),
            ],
            vec![
                authorization(
                    "exec:tcc-musl-selfhost-build:tcc-v2",
                    &v2,
                    TCC_MUSL_V2_BUILD_STAGE_ID,
                    crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
                ),
                authorization(
                    "exec:tcc-musl-selfhost-build:tinycc26",
                    &tinycc,
                    TINYCC_FINAL_STAGE_ID,
                    crate::stagex_tinycc::TINYCC_FINAL_BLAKE3,
                ),
            ],
        ),
        mes_stage_plan(
            TCC_SELFHOST_SMOKE_STAGE_ID,
            &[TCC_SELFHOST_BUILD_STAGE_ID],
            &[],
            &["tcc-musl-selfhost"],
            &["tcc-musl-selfhost-smoke-object".to_string()],
            vec![authorization(
                "exec:tcc-musl-selfhost-smoke:tcc",
                &selfhost,
                TCC_SELFHOST_BUILD_STAGE_ID,
                crate::stagex_tcc_selfhost::COMPILER_BLAKE3,
            )],
        ),
    ]
}

fn musl_native_stage_plans(tcc_musl_v2_root: &Path, selfhost_root: &Path, native_root: &Path) -> Vec<StagexStagePlan> {
    let predecessor = tcc_musl_v2_root.join("output/bin/tcc-0.9.27-musl-v2");
    let selfhost = selfhost_root.join("output/bin/tcc-0.9.27-musl-selfhost");
    let smoke_binary = native_root.join("smoke/native-musl-smoke");
    let build_outputs = std::iter::once("musl-native-configured-source".to_string())
        .chain(
            crate::stagex_musl_native::EXPECTED_OUTPUTS
                .iter()
                .filter(|output| {
                    output.artifact_id != "musl-native-smoke-binary"
                        && output.artifact_id != "musl-native-validation-receipt"
                })
                .map(|output| output.artifact_id.to_string()),
        )
        .collect::<Vec<_>>();
    let smoke_digest = crate::stagex_musl_native::EXPECTED_OUTPUTS
        .iter()
        .find(|output| output.artifact_id == "musl-native-smoke-binary")
        .expect("native musl smoke output has a fixed identity")
        .digest_blake3;
    vec![
        mes_stage_plan(
            MUSL_NATIVE_BUILD_STAGE_ID,
            &[
                TCC_SELFHOST_BUILD_STAGE_ID,
                TCC_SELFHOST_SMOKE_STAGE_ID,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                TCC_MUSL_V2_SMOKE_STAGE_ID,
            ],
            &["musl-1.1.24-source", "musl-native-recipe-source"],
            &["tcc-musl-selfhost", "tcc-musl-v2"],
            &build_outputs,
            vec![
                authorization(
                    "exec:musl-native-build:selfhost",
                    &selfhost,
                    TCC_SELFHOST_BUILD_STAGE_ID,
                    crate::stagex_tcc_selfhost::COMPILER_BLAKE3,
                ),
                authorization(
                    "exec:musl-native-build:predecessor",
                    &predecessor,
                    TCC_MUSL_V2_BUILD_STAGE_ID,
                    crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
                ),
            ],
        ),
        mes_stage_plan(
            MUSL_NATIVE_SMOKE_STAGE_ID,
            &[MUSL_NATIVE_BUILD_STAGE_ID, TCC_SELFHOST_BUILD_STAGE_ID],
            &[],
            &[
                "musl-native-libc",
                "musl-native-crt1",
                "musl-native-headers",
                "tcc-musl-selfhost",
            ],
            &["musl-native-smoke-binary".to_string()],
            vec![authorization(
                "exec:musl-native-smoke:selfhost",
                &selfhost,
                TCC_SELFHOST_BUILD_STAGE_ID,
                crate::stagex_tcc_selfhost::COMPILER_BLAKE3,
            )],
        ),
        mes_stage_plan(
            MUSL_NATIVE_EXECUTION_STAGE_ID,
            &[MUSL_NATIVE_SMOKE_STAGE_ID, TCC_MUSL_V2_BUILD_STAGE_ID],
            &[],
            &["musl-native-smoke-binary", "tcc-musl-v2"],
            &["musl-native-validation-receipt".to_string()],
            vec![
                authorization(
                    "exec:musl-native-execution:binary",
                    &smoke_binary,
                    MUSL_NATIVE_SMOKE_STAGE_ID,
                    smoke_digest,
                ),
                authorization(
                    "exec:musl-native-execution:predecessor",
                    &predecessor,
                    TCC_MUSL_V2_BUILD_STAGE_ID,
                    crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
                ),
            ],
        ),
    ]
}

fn m4_stage_plans(tcc_musl_v2_root: &Path, musl_native_root: &Path, m4_root: &Path) -> Vec<StagexStagePlan> {
    let compiler = tcc_musl_v2_root.join("output/bin/tcc-0.9.27-musl-v2");
    let m4 = m4_root.join("output/bin/m4");
    let smoke_outputs = crate::stagex_m4::M4_EXPECTED_OUTPUTS
        .iter()
        .filter(|output| output.artifact_id != "m4-1.4.7")
        .map(|output| output.artifact_id.to_string())
        .collect::<Vec<_>>();
    assert!(musl_native_root.join("output/lib/libc.a").is_absolute());
    assert_eq!(smoke_outputs.len(), crate::stagex_m4::M4_EXPECTED_OUTPUTS.len() - 1);
    vec![
        mes_stage_plan(
            M4_BUILD_STAGE_ID,
            &[
                MUSL_NATIVE_BUILD_STAGE_ID,
                MUSL_NATIVE_SMOKE_STAGE_ID,
                MUSL_NATIVE_EXECUTION_STAGE_ID,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                TCC_MUSL_V2_SMOKE_STAGE_ID,
            ],
            &[
                crate::stagex_m4::M4_SOURCE_ARTIFACT_ID,
                crate::stagex_m4::M4_RECIPE_ARTIFACT_ID,
            ],
            &[
                "tcc-musl-v2",
                "musl-native-libc",
                "musl-native-crt1",
                "musl-native-headers",
            ],
            &["m4-configured-source".to_string(), "m4-1.4.7".to_string()],
            vec![authorization(
                "exec:m4-materialization:tcc-musl-v2",
                &compiler,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            )],
        ),
        mes_stage_plan(M4_SMOKE_STAGE_ID, &[M4_BUILD_STAGE_ID], &[], &["m4-1.4.7"], &smoke_outputs, vec![
            authorization("exec:m4-smoke:m4", &m4, M4_BUILD_STAGE_ID, crate::stagex_m4::M4_FINAL_BLAKE3),
        ]),
    ]
}

fn diffutils_stage_plans(
    tcc_musl_v2_root: &Path,
    musl_native_root: &Path,
    diffutils_root: &Path,
) -> Vec<StagexStagePlan> {
    const DIFFUTILS_BINARY_OUTPUT_COUNT: usize = 2;
    const DIFFUTILS_SMOKE_OUTPUT_COUNT: usize =
        crate::stagex_diffutils::DIFFUTILS_EXPECTED_OUTPUTS.len() - DIFFUTILS_BINARY_OUTPUT_COUNT;
    let compiler = tcc_musl_v2_root.join("output/bin/tcc-0.9.27-musl-v2");
    let diff = diffutils_root.join("output/bin/diff");
    let cmp = diffutils_root.join("output/bin/cmp");
    let smoke_outputs = crate::stagex_diffutils::DIFFUTILS_EXPECTED_OUTPUTS
        .iter()
        .filter(|output| output.artifact_id != "diffutils-diff-2.7" && output.artifact_id != "diffutils-cmp-2.7")
        .map(|output| output.artifact_id.to_string())
        .collect::<Vec<_>>();
    assert!(musl_native_root.join("output/lib/libc.a").is_absolute());
    assert_eq!(smoke_outputs.len(), DIFFUTILS_SMOKE_OUTPUT_COUNT);
    vec![
        mes_stage_plan(
            DIFFUTILS_BUILD_STAGE_ID,
            &[
                M4_SMOKE_STAGE_ID,
                MUSL_NATIVE_BUILD_STAGE_ID,
                MUSL_NATIVE_SMOKE_STAGE_ID,
                MUSL_NATIVE_EXECUTION_STAGE_ID,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                TCC_MUSL_V2_SMOKE_STAGE_ID,
            ],
            &[
                crate::stagex_diffutils::DIFFUTILS_SOURCE_ARTIFACT_ID,
                crate::stagex_diffutils::DIFFUTILS_RECIPE_ARTIFACT_ID,
            ],
            &[
                "tcc-musl-v2",
                "musl-native-libc",
                "musl-native-crt1",
                "musl-native-headers",
            ],
            &[
                "diffutils-configured-source".to_string(),
                "diffutils-diff-2.7".to_string(),
                "diffutils-cmp-2.7".to_string(),
            ],
            vec![authorization(
                "exec:diffutils-materialization:tcc-musl-v2",
                &compiler,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            )],
        ),
        mes_stage_plan(
            DIFFUTILS_SMOKE_STAGE_ID,
            &[DIFFUTILS_BUILD_STAGE_ID],
            &[],
            &["diffutils-diff-2.7", "diffutils-cmp-2.7"],
            &smoke_outputs,
            vec![
                authorization(
                    "exec:diffutils-smoke:diff",
                    &diff,
                    DIFFUTILS_BUILD_STAGE_ID,
                    crate::stagex_diffutils::DIFFUTILS_DIFF_BLAKE3,
                ),
                authorization(
                    "exec:diffutils-smoke:cmp",
                    &cmp,
                    DIFFUTILS_BUILD_STAGE_ID,
                    crate::stagex_diffutils::DIFFUTILS_CMP_BLAKE3,
                ),
            ],
        ),
    ]
}

fn grep_stage_plans(tcc_musl_v2_root: &Path, musl_native_root: &Path, grep_root: &Path) -> Vec<StagexStagePlan> {
    const GREP_BUILD_OUTPUT_COUNT: usize = 4;
    const GREP_SMOKE_OUTPUT_COUNT: usize = crate::stagex_grep::GREP_EXPECTED_OUTPUTS.len() - GREP_BUILD_OUTPUT_COUNT;
    let compiler = tcc_musl_v2_root.join("output/bin/tcc-0.9.27-musl-v2");
    let grep = grep_root.join("output/bin/grep");
    let smoke_outputs = crate::stagex_grep::GREP_EXPECTED_OUTPUTS
        .iter()
        .filter(|output| output.artifact_id.ends_with("-observation"))
        .map(|output| output.artifact_id.to_string())
        .collect::<Vec<_>>();
    assert!(musl_native_root.join("output/lib/libc.a").is_absolute());
    assert_eq!(smoke_outputs.len(), GREP_SMOKE_OUTPUT_COUNT);
    vec![
        mes_stage_plan(
            GREP_BUILD_STAGE_ID,
            &[
                DIFFUTILS_SMOKE_STAGE_ID,
                MUSL_NATIVE_BUILD_STAGE_ID,
                MUSL_NATIVE_SMOKE_STAGE_ID,
                MUSL_NATIVE_EXECUTION_STAGE_ID,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                TCC_MUSL_V2_SMOKE_STAGE_ID,
            ],
            &[
                crate::stagex_grep::GREP_SOURCE_ARTIFACT_ID,
                crate::stagex_grep::GREP_RECIPE_ARTIFACT_ID,
                crate::stagex_grep::GREP_RUNNER_SOURCE_ARTIFACT_ID,
            ],
            &[
                "tcc-musl-v2",
                "musl-native-libc",
                "musl-native-crt1",
                "musl-native-headers",
            ],
            &[
                "grep-configured-source".to_string(),
                "grep-2.4-runner".to_string(),
                "egrep-2.4-runner".to_string(),
                "fgrep-2.4-runner".to_string(),
                "grep-2.4-bridge-script".to_string(),
            ],
            vec![authorization(
                "exec:grep-materialization:tcc-musl-v2",
                &compiler,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            )],
        ),
        mes_stage_plan(GREP_SMOKE_STAGE_ID, &[GREP_BUILD_STAGE_ID], &[], &["grep-2.4-runner"], &smoke_outputs, vec![
            authorization("exec:grep-smoke:grep", &grep, GREP_BUILD_STAGE_ID, crate::stagex_grep::GREP_RUNNER_BLAKE3),
        ]),
    ]
}

fn gawk_stage_plans(tcc_musl_v2_root: &Path, musl_native_root: &Path, gawk_root: &Path) -> Vec<StagexStagePlan> {
    const GAWK_BUILD_OUTPUT_COUNT: usize = 2;
    const GAWK_SMOKE_OUTPUT_COUNT: usize = crate::stagex_gawk::GAWK_EXPECTED_OUTPUTS.len() - GAWK_BUILD_OUTPUT_COUNT;
    let compiler = tcc_musl_v2_root.join("output/bin/tcc-0.9.27-musl-v2");
    let gawk = gawk_root.join("output/bin/gawk");
    let smoke_outputs = crate::stagex_gawk::GAWK_EXPECTED_OUTPUTS
        .iter()
        .filter(|output| output.artifact_id.ends_with("-observation"))
        .map(|output| output.artifact_id.to_string())
        .collect::<Vec<_>>();
    assert!(musl_native_root.join("output/lib/libc.a").is_absolute());
    assert_eq!(smoke_outputs.len(), GAWK_SMOKE_OUTPUT_COUNT);
    vec![
        mes_stage_plan(
            GAWK_BUILD_STAGE_ID,
            &[
                GREP_SMOKE_STAGE_ID,
                MUSL_NATIVE_BUILD_STAGE_ID,
                MUSL_NATIVE_SMOKE_STAGE_ID,
                MUSL_NATIVE_EXECUTION_STAGE_ID,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                TCC_MUSL_V2_SMOKE_STAGE_ID,
            ],
            &[
                crate::stagex_gawk::GAWK_SOURCE_ARTIFACT_ID,
                crate::stagex_gawk::GAWK_RECIPE_ARTIFACT_ID,
            ],
            &[
                "tcc-musl-v2",
                "musl-native-libc",
                "musl-native-crt1",
                "musl-native-headers",
            ],
            &[
                "gawk-configured-source".to_string(),
                "gawk-3.0.4".to_string(),
                "awk-3.0.4-alias".to_string(),
            ],
            vec![authorization(
                "exec:gawk-materialization:tcc-musl-v2",
                &compiler,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            )],
        ),
        mes_stage_plan(GAWK_SMOKE_STAGE_ID, &[GAWK_BUILD_STAGE_ID], &[], &["gawk-3.0.4"], &smoke_outputs, vec![
            authorization("exec:gawk-smoke:gawk", &gawk, GAWK_BUILD_STAGE_ID, crate::stagex_gawk::GAWK_BINARY_BLAKE3),
        ]),
    ]
}

fn bison_stage_plans(
    tcc_musl_v2_root: &Path,
    musl_native_root: &Path,
    m4_root: &Path,
    bison_root: &Path,
) -> Vec<StagexStagePlan> {
    const BISON_BUILD_OUTPUT_COUNT: usize = 2;
    const BISON_SMOKE_OUTPUT_COUNT: usize =
        crate::stagex_bison::BISON_EXPECTED_OUTPUTS.len() - BISON_BUILD_OUTPUT_COUNT;
    let compiler = tcc_musl_v2_root.join("output/bin/tcc-0.9.27-musl-v2");
    let m4 = m4_root.join("output/bin/m4");
    let bison = bison_root.join("output/bin/bison");
    let smoke_outputs = crate::stagex_bison::BISON_EXPECTED_OUTPUTS
        .iter()
        .filter(|output| !matches!(output.artifact_id, "bison-2.3" | "bison-2.3-runtime-data"))
        .map(|output| output.artifact_id.to_string())
        .collect::<Vec<_>>();
    assert!(musl_native_root.join("output/lib/libc.a").is_absolute());
    assert_eq!(smoke_outputs.len(), BISON_SMOKE_OUTPUT_COUNT);
    vec![
        mes_stage_plan(
            BISON_BUILD_STAGE_ID,
            &[
                GAWK_SMOKE_STAGE_ID,
                M4_BUILD_STAGE_ID,
                M4_SMOKE_STAGE_ID,
                MUSL_NATIVE_BUILD_STAGE_ID,
                MUSL_NATIVE_SMOKE_STAGE_ID,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                TCC_MUSL_V2_SMOKE_STAGE_ID,
            ],
            &[
                crate::stagex_bison::BISON_SOURCE_ARTIFACT_ID,
                crate::stagex_bison::BISON_RECIPE_ARTIFACT_ID,
            ],
            &[
                "tcc-musl-v2",
                "musl-native-libc",
                "musl-native-crt1",
                "musl-native-headers",
                "m4-1.4.7",
            ],
            &[
                "bison-configured-source".to_string(),
                "bison-2.3".to_string(),
                "bison-2.3-runtime-data".to_string(),
            ],
            vec![authorization(
                "exec:bison-materialization:tcc-musl-v2",
                &compiler,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            )],
        ),
        mes_stage_plan(
            BISON_SMOKE_STAGE_ID,
            &[BISON_BUILD_STAGE_ID, M4_BUILD_STAGE_ID],
            &[],
            &["bison-2.3", "bison-2.3-runtime-data", "m4-1.4.7"],
            &smoke_outputs,
            vec![
                authorization(
                    "exec:bison-smoke:bison",
                    &bison,
                    BISON_BUILD_STAGE_ID,
                    crate::stagex_bison::BISON_BINARY_BLAKE3,
                ),
                authorization("exec:bison-smoke:m4", &m4, M4_BUILD_STAGE_ID, crate::stagex_m4::M4_FINAL_BLAKE3),
            ],
        ),
    ]
}

fn flex_stage_plans(
    tcc_musl_v2_root: &Path,
    musl_native_root: &Path,
    m4_root: &Path,
    flex_root: &Path,
) -> Vec<StagexStagePlan> {
    const FLEX_BUILD_OUTPUT_COUNT: usize = 4;
    const FLEX_SMOKE_OUTPUT_COUNT: usize = crate::stagex_flex::FLEX_EXPECTED_OUTPUTS.len() - FLEX_BUILD_OUTPUT_COUNT;
    let compiler = tcc_musl_v2_root.join("output/bin/tcc-0.9.27-musl-v2");
    let m4 = m4_root.join("output/bin/m4");
    let flex = flex_root.join("output/bin/flex");
    let consumer = flex_root.join("libfl-consumer");
    let smoke_outputs = crate::stagex_flex::FLEX_EXPECTED_OUTPUTS
        .iter()
        .filter(|output| {
            !matches!(output.artifact_id, "flex-2.6.4" | "flex-libfl" | "flex-cxx-header" | "flex-libfl-consumer")
        })
        .map(|output| output.artifact_id.to_string())
        .collect::<Vec<_>>();
    assert!(musl_native_root.join("output/lib/libc.a").is_absolute());
    assert_eq!(smoke_outputs.len(), FLEX_SMOKE_OUTPUT_COUNT);
    vec![
        mes_stage_plan(
            FLEX_BUILD_STAGE_ID,
            &[
                BISON_SMOKE_STAGE_ID,
                M4_BUILD_STAGE_ID,
                M4_SMOKE_STAGE_ID,
                MUSL_NATIVE_BUILD_STAGE_ID,
                MUSL_NATIVE_SMOKE_STAGE_ID,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                TCC_MUSL_V2_SMOKE_STAGE_ID,
            ],
            &[
                crate::stagex_flex::FLEX_SOURCE_ARTIFACT_ID,
                crate::stagex_flex::FLEX_RECIPE_ARTIFACT_ID,
            ],
            &[
                "tcc-musl-v2",
                "musl-native-libc",
                "musl-native-crt1",
                "musl-native-headers",
                "m4-1.4.7",
            ],
            &[
                "flex-configured-source".to_string(),
                "flex-2.6.4".to_string(),
                "flex-libfl".to_string(),
                "flex-cxx-header".to_string(),
                "flex-libfl-consumer".to_string(),
            ],
            vec![authorization(
                "exec:flex-materialization:tcc-musl-v2",
                &compiler,
                TCC_MUSL_V2_BUILD_STAGE_ID,
                crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            )],
        ),
        mes_stage_plan(
            FLEX_SMOKE_STAGE_ID,
            &[FLEX_BUILD_STAGE_ID, M4_BUILD_STAGE_ID],
            &[],
            &["flex-2.6.4", "flex-libfl", "flex-libfl-consumer", "m4-1.4.7"],
            &smoke_outputs,
            vec![
                authorization(
                    "exec:flex-smoke:flex",
                    &flex,
                    FLEX_BUILD_STAGE_ID,
                    crate::stagex_flex::FLEX_BINARY_BLAKE3,
                ),
                authorization(
                    "exec:flex-smoke:libfl-consumer",
                    &consumer,
                    FLEX_BUILD_STAGE_ID,
                    crate::stagex_flex::FLEX_LIBFL_CONSUMER_BLAKE3,
                ),
                authorization("exec:flex-smoke:m4", &m4, M4_BUILD_STAGE_ID, crate::stagex_m4::M4_FINAL_BLAKE3),
            ],
        ),
    ]
}

fn musl_pass2_stage_plans(tcc_musl_root: &Path) -> Vec<StagexStagePlan> {
    let compiler = tcc_musl_root.join("output/bin/tcc-0.9.27-musl");
    let source_artifact_ids = crate::stagex_musl::pass2_source_artifact_digests()
        .into_iter()
        .map(|(artifact_id, _)| artifact_id)
        .chain(std::iter::once("musl-1.1.24-source"))
        .collect::<Vec<_>>();
    vec![
        mes_stage_plan(
            MUSL_PASS2_BUILD_STAGE_ID,
            &[TCC_MUSL_BUILD_STAGE_ID, TCC_MUSL_SMOKE_STAGE_ID, MUSL_BUILD_STAGE_ID],
            &source_artifact_ids,
            &["tcc-musl", "tcc-musl-libtcc1", "musl-libc", "musl-crt1", "musl-headers"],
            &[
                "musl-pass2-configured-source".to_string(),
                "musl-pass2-libc".to_string(),
                "musl-pass2-crt1".to_string(),
                "musl-pass2-crti".to_string(),
                "musl-pass2-crtn".to_string(),
                "musl-pass2-libm".to_string(),
                "musl-pass2-librt".to_string(),
                "musl-pass2-libpthread".to_string(),
                "musl-pass2-libcrypt".to_string(),
                "musl-pass2-libutil".to_string(),
                "musl-pass2-libxnet".to_string(),
                "musl-pass2-libresolv".to_string(),
                "musl-pass2-libdl".to_string(),
                "musl-pass2-headers".to_string(),
            ],
            vec![authorization(
                "exec:musl-pass2-materialization:tcc-musl",
                &compiler,
                TCC_MUSL_BUILD_STAGE_ID,
                crate::stagex_tcc_musl::TCC_MUSL_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            MUSL_PASS2_SMOKE_STAGE_ID,
            &[MUSL_PASS2_BUILD_STAGE_ID, TCC_MUSL_BUILD_STAGE_ID],
            &[],
            &[
                "musl-pass2-libc",
                "musl-pass2-crt1",
                "musl-pass2-headers",
                "tcc-musl-libtcc1",
            ],
            &[
                "musl-pass2-smoke-binary".to_string(),
                "musl-pass2-negative-observation".to_string(),
            ],
            vec![authorization(
                "exec:musl-pass2-smoke:tcc-musl",
                &compiler,
                TCC_MUSL_BUILD_STAGE_ID,
                crate::stagex_tcc_musl::TCC_MUSL_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn tcc_musl_stage_plans(prep_root: &Path, tcc_musl_root: &Path) -> Vec<StagexStagePlan> {
    let prep = prep_root.join("output/bin/tcc-musl-prep");
    let compiler = tcc_musl_root.join("output/bin/tcc-0.9.27-musl");
    vec![
        mes_stage_plan(
            TCC_MUSL_BUILD_STAGE_ID,
            &[TCC_MUSL_PREP_BUILD_STAGE_ID, MUSL_BUILD_STAGE_ID, MUSL_SMOKE_STAGE_ID],
            &[
                "tinycc-0.9.27-source",
                "tinycc-0.9.27-stagex-patch",
                "tcc-musl-recipe-source",
            ],
            &[
                "tcc-musl-prep",
                "tcc-musl-prep-libc",
                "tcc-musl-prep-crt1",
                "tcc-musl-prep-libtcc1",
                "musl-libc",
                "musl-crt1",
                "musl-headers",
            ],
            &[
                "tcc-musl-configured-source".to_string(),
                "tcc-musl".to_string(),
                "tcc-musl-alias".to_string(),
                "tcc-musl-libtcc1".to_string(),
            ],
            vec![authorization(
                "exec:tcc-musl-materialization:tcc-musl-prep",
                &prep,
                TCC_MUSL_PREP_BUILD_STAGE_ID,
                crate::stagex_tcc_musl_prep::TCC_MUSL_PREP_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            TCC_MUSL_SMOKE_STAGE_ID,
            &[TCC_MUSL_BUILD_STAGE_ID, MUSL_BUILD_STAGE_ID],
            &[],
            &["tcc-musl", "tcc-musl-libtcc1", "musl-libc", "musl-crt1"],
            &[
                "tcc-musl-positive-object".to_string(),
                "tcc-musl-positive-binary".to_string(),
                "tcc-musl-negative-observation".to_string(),
            ],
            vec![authorization(
                "exec:tcc-musl-smoke:tcc",
                &compiler,
                TCC_MUSL_BUILD_STAGE_ID,
                crate::stagex_tcc_musl::TCC_MUSL_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn musl_stage_plans(prep_root: &Path) -> Vec<StagexStagePlan> {
    let compiler = prep_root.join("output/bin/tcc-musl-prep");
    let source_artifacts = crate::stagex_musl::source_artifact_digests()
        .into_iter()
        .map(|(artifact_id, _)| artifact_id)
        .collect::<Vec<_>>();
    let build_outputs = std::iter::once("musl-configured-source".to_string())
        .chain(crate::stagex_musl::MUSL_EXPECTED_OUTPUTS.iter().filter_map(|output| {
            if output.artifact_id == "musl-smoke-binary" {
                None
            } else {
                Some(output.artifact_id.to_string())
            }
        }))
        .collect::<Vec<_>>();
    vec![
        mes_stage_plan(
            MUSL_BUILD_STAGE_ID,
            &[TCC_MUSL_PREP_BUILD_STAGE_ID, TCC_MUSL_PREP_SMOKE_STAGE_ID],
            &source_artifacts,
            &[
                "tcc-musl-prep",
                "tcc-musl-prep-libc",
                "tcc-musl-prep-crt1",
                "tcc-musl-prep-libtcc1",
                "tcc-musl-prep-headers",
            ],
            &build_outputs,
            vec![authorization(
                "exec:musl-materialization:tcc-musl-prep",
                &compiler,
                TCC_MUSL_PREP_BUILD_STAGE_ID,
                crate::stagex_tcc_musl_prep::TCC_MUSL_PREP_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            MUSL_SMOKE_STAGE_ID,
            &[MUSL_BUILD_STAGE_ID, TCC_MUSL_PREP_BUILD_STAGE_ID],
            &[],
            &["musl-libc", "musl-crt1", "musl-headers", "tcc-musl-prep-libtcc1"],
            &["musl-smoke-binary".to_string(), "musl-negative-observation".to_string()],
            vec![authorization(
                "exec:musl-smoke:tcc-musl-prep",
                &compiler,
                TCC_MUSL_PREP_BUILD_STAGE_ID,
                crate::stagex_tcc_musl_prep::TCC_MUSL_PREP_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn tcc_musl_prep_stage_plans(tinycc27_root: &Path, prep_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc27 = tinycc27_root.join("output/bin/tcc");
    let prep = prep_root.join("output/bin/tcc-musl-prep");
    vec![
        mes_stage_plan(
            TCC_MUSL_PREP_BUILD_STAGE_ID,
            &[
                BASH_BUILD_STAGE_ID,
                BASH_SMOKE_STAGE_ID,
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[
                "tinycc-0.9.27-source",
                "tinycc-0.9.27-stagex-patch",
                "tcc-musl-prep-recipe-source",
            ],
            &[
                "bash-smoke-output",
                "tinycc-0.9.27",
                "tinycc27-libc",
                "tinycc-crt1",
                "tinycc-libtcc1",
            ],
            &[
                "tcc-musl-prep-configured-source".to_string(),
                "tcc-musl-prep".to_string(),
                "tcc-musl-prep-alias".to_string(),
                "tcc-musl-prep-libc".to_string(),
                "tcc-musl-prep-crt1".to_string(),
                "tcc-musl-prep-libtcc1".to_string(),
                "tcc-musl-prep-headers".to_string(),
            ],
            vec![authorization(
                "exec:tcc-musl-prep-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            TCC_MUSL_PREP_SMOKE_STAGE_ID,
            &[TCC_MUSL_PREP_BUILD_STAGE_ID],
            &[],
            &["tcc-musl-prep", "tcc-musl-prep-headers"],
            &[
                "tcc-musl-prep-positive-object".to_string(),
                "tcc-musl-prep-negative-observation".to_string(),
            ],
            vec![authorization(
                "exec:tcc-musl-prep-smoke:tcc",
                &prep,
                TCC_MUSL_PREP_BUILD_STAGE_ID,
                crate::stagex_tcc_musl_prep::TCC_MUSL_PREP_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn bash_stage_plans(tinycc27_root: &Path, bash_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc27 = tinycc27_root.join("output/bin/tcc");
    let bash = bash_root.join("output/bin/bash");
    let source_artifacts = crate::stagex_bash::source_artifact_digests()
        .into_iter()
        .map(|(artifact_id, _)| artifact_id)
        .collect::<Vec<_>>();
    vec![
        mes_stage_plan(
            BASH_BUILD_STAGE_ID,
            &[
                OYACC_BUILD_STAGE_ID,
                OYACC_SMOKE_STAGE_ID,
                COREUTILS_SMOKE_STAGE_ID,
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &source_artifacts,
            &[
                "oyacc-smoke-output",
                "coreutils-smoke",
                "tinycc-0.9.27",
                "tinycc27-libc",
                "tinycc-crt1",
                "tinycc-libtcc1",
            ],
            &[
                "bash-configured-source".to_string(),
                "bash-2.05b".to_string(),
                "sh-2.05b".to_string(),
            ],
            vec![authorization(
                "exec:bash-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            BASH_SMOKE_STAGE_ID,
            &[BASH_BUILD_STAGE_ID],
            &[],
            &["bash-2.05b"],
            &["bash-smoke-output".to_string(), "bash-negative-observation".to_string()],
            vec![authorization(
                "exec:bash-smoke:bash",
                &bash,
                BASH_BUILD_STAGE_ID,
                crate::stagex_bash::BASH_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn coreutils_stage_plans(tinycc27_root: &Path, patch_root: &Path, coreutils_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc27 = tinycc27_root.join("output/bin/tcc");
    let patch = patch_root.join("output/bin/patch");
    let binary_root = coreutils_root.join("output/bin");
    let build_outputs = crate::stagex_coreutils::COREUTILS_EXPECTED_OUTPUTS
        .iter()
        .filter(|output| output.artifact_id != "coreutils-smoke")
        .map(|output| output.artifact_id.to_string())
        .collect::<Vec<_>>();
    let smoke_authorizations = coreutils_smoke_executables()
        .into_iter()
        .map(|(name, digest)| {
            authorization(
                &format!("exec:coreutils-smoke:{name}"),
                &binary_root.join(name),
                COREUTILS_BUILD_STAGE_ID,
                digest,
            )
        })
        .collect::<Vec<_>>();
    vec![
        mes_stage_plan(
            COREUTILS_PATCH_STAGE_ID,
            &[BZIP2_BUILD_STAGE_ID, BZIP2_SMOKE_STAGE_ID, GNU_PATCH_BUILD_STAGE_ID],
            &[
                "coreutils-5.0-source",
                "coreutils-5.0-config-header-source",
                "coreutils-modechange-patch-source",
                "coreutils-mbstate-patch-source",
                "coreutils-ls-strcmp-patch-source",
                "coreutils-touch-getdate-patch-source",
                "coreutils-tac-uint64-patch-source",
                "coreutils-expr-strcmp-patch-source",
                "coreutils-sort-locale-patch-source",
                "coreutils-hash-tcc-patch-source",
            ],
            &["gnu-patch-2.5.9", "bzip2-smoke"],
            &["coreutils-configured-source".to_string()],
            vec![authorization(
                "exec:coreutils-source-patch:patch",
                &patch,
                GNU_PATCH_BUILD_STAGE_ID,
                crate::stagex_gnu_patch::GNU_PATCH_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            COREUTILS_BUILD_STAGE_ID,
            &[
                COREUTILS_PATCH_STAGE_ID,
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[],
            &[
                "coreutils-configured-source",
                "tinycc-0.9.27",
                "tinycc27-libc",
                "tinycc-crt1",
                "tinycc-libtcc1",
            ],
            &build_outputs,
            vec![authorization(
                "exec:coreutils-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            COREUTILS_SMOKE_STAGE_ID,
            &[COREUTILS_BUILD_STAGE_ID],
            &[],
            &[
                "coreutils-mkdir",
                "coreutils-echo",
                "coreutils-cp",
                "coreutils-cat",
                "coreutils-test",
            ],
            &[
                "coreutils-smoke".to_string(),
                "coreutils-negative-observation".to_string(),
            ],
            smoke_authorizations,
        ),
    ]
}

fn coreutils_smoke_executables() -> [(&'static str, &'static str); 5] {
    [
        ("mkdir", "b94fc26390ef29d55b71e608b800fa0451ff477b33c15ff3d2be3c8a2a06621b"),
        ("echo", "3ce3cfec07fda35f97485b30fddd8a14f4cb04bd8427d2aa3acc4e94fd650a3f"),
        ("cp", "8c11ead9af84f2371178ce892afbac6daa416c445f2575a2300b2b5ffadf17f3"),
        ("cat", "3d9de9e7f81612a74e75312f22d038b665e69c5d9590662c293843e9711cf020"),
        ("test", "87baf4f61820a2861bbb1a08b3bd9b4c7a5b8baed66ddb0e152d7a981ae27669"),
    ]
}

fn sed_stage_plans(tinycc27_root: &Path, sed_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc27 = tinycc27_root.join("output/bin/tcc");
    let sed = sed_root.join("output/bin/sed");
    vec![
        mes_stage_plan(
            SED_BUILD_STAGE_ID,
            &[
                TAR_SMOKE_STAGE_ID,
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[crate::stagex_sed::SED_SOURCE_ARTIFACT_ID],
            &[
                "tinycc-0.9.27",
                "tinycc27-libc",
                "tinycc-crt1",
                "tinycc-libtcc1",
                "tar-smoke",
            ],
            &["sed-4.0.9".to_string()],
            vec![authorization(
                "exec:sed-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            SED_SMOKE_STAGE_ID,
            &[SED_BUILD_STAGE_ID],
            &[],
            &["sed-4.0.9"],
            &[
                "sed-smoke".to_string(),
                "sed-version-observation".to_string(),
                "sed-negative-observation".to_string(),
            ],
            vec![authorization(
                "exec:sed-smoke:sed",
                &sed,
                SED_BUILD_STAGE_ID,
                crate::stagex_sed::SED_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn tar_stage_plans(tinycc27_root: &Path, tar_root: &Path) -> Vec<StagexStagePlan> {
    let tinycc27 = tinycc27_root.join("output/bin/tcc");
    let tar = tar_root.join("output/bin/tar");
    vec![
        mes_stage_plan(
            TAR_BUILD_STAGE_ID,
            &[
                GZIP_SMOKE_STAGE_ID,
                TINYCC27_BUILD_STAGE_ID,
                TINYCC27_RUNTIME_STAGE_ID,
                TINYCC_RUNTIME_STAGE_ID,
            ],
            &[
                crate::stagex_tar::TAR_SOURCE_ARTIFACT_ID,
                crate::stagex_tar::TAR_GETDATE_SOURCE_ARTIFACT_ID,
            ],
            &[
                "tinycc-0.9.27",
                "tinycc27-libc",
                "tinycc-crt1",
                "tinycc-libtcc1",
                "gzip-smoke",
            ],
            &["tar-1.12".to_string()],
            vec![authorization(
                "exec:tar-materialization:tinycc27",
                &tinycc27,
                TINYCC27_BUILD_STAGE_ID,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
            )],
        ),
        mes_stage_plan(
            TAR_SMOKE_STAGE_ID,
            &[TAR_BUILD_STAGE_ID],
            &[],
            &["tar-1.12"],
            &[
                "tar-smoke".to_string(),
                "tar-version-observation".to_string(),
                "tar-negative-observation".to_string(),
            ],
            vec![authorization(
                "exec:tar-smoke:tar",
                &tar,
                TAR_BUILD_STAGE_ID,
                crate::stagex_tar::TAR_FINAL_BLAKE3,
            )],
        ),
    ]
}

fn mes_runtime_stage_plans(stage0_root: &Path, mes_root: &Path) -> Vec<StagexStagePlan> {
    let runtime_outputs = crate::stagex_mes_lib::MES_RUNTIME_EXPECTED_OUTPUTS
        .iter()
        .filter(|expected| expected.artifact_id != "mes-m2")
        .map(|expected| expected.artifact_id.to_string())
        .collect::<Vec<_>>();
    vec![
        mes_stage_plan(
            MES_NYACC_STAGE_ID,
            &[MES_M2_STAGE_ID],
            &["nyacc-1.00.2-source"],
            &["mes-m2"],
            &["nyacc-generated-tables".to_string()],
            vec![mes_m2_authorization(MES_NYACC_STAGE_ID, mes_root)],
        ),
        mes_stage_plan(
            MES_RUNTIME_STAGE_ID,
            &[
                MES_NYACC_STAGE_ID,
                MES_M2_STAGE_ID,
                "stage0-m1",
                "stage0-full-blood-elf",
            ],
            &["mes-0.27.1-source", "nyacc-1.00.2-source"],
            &["nyacc-generated-tables", "mes-m2", "stage0-m1", "stage0-full-blood-elf"],
            &runtime_outputs,
            vec![
                mes_m2_authorization(MES_RUNTIME_STAGE_ID, mes_root),
                stage0_authorization(MES_RUNTIME_STAGE_ID, stage0_root, "stage0-m1"),
                stage0_full_authorization(MES_RUNTIME_STAGE_ID, stage0_root, "stage0-full-blood-elf"),
            ],
        ),
    ]
}

fn mes_stage_plan(
    stage_id: &str,
    predecessors: &[&str],
    sources: &[&str],
    inputs: &[&str],
    outputs: &[String],
    executable_authorizations: Vec<StagexExecutableAuthorization>,
) -> StagexStagePlan {
    StagexStagePlan {
        id: stage_id.to_string(),
        immediate_predecessor_stage_ids: predecessors.iter().map(|value| (*value).to_string()).collect(),
        source_artifact_ids: sources.iter().map(|value| (*value).to_string()).collect(),
        input_artifact_ids: inputs.iter().map(|value| (*value).to_string()).collect(),
        output_artifact_ids: outputs.to_vec(),
        executable_authorizations,
        timeout_ms_max: MES_STAGE_TIMEOUT_MS,
        output_bytes_max: MES_OUTPUT_MAX_BYTES,
        parallel_job_count_max: STAGE_JOB_COUNT,
    }
}

fn mes_m2_authorization(stage_id: &str, mes_root: &Path) -> StagexExecutableAuthorization {
    authorization(
        &format!("exec:{stage_id}:mes-m2"),
        &mes_root.join("bin/mes-m2"),
        MES_M2_STAGE_ID,
        crate::stagex_mes::MES_M2_BLAKE3,
    )
}

pub(super) fn planned_binutils_executables(binutils_root: &Path) -> Vec<PlannedExecutable> {
    const FIXED_PLANNED_EXECUTABLE_COUNT: usize = 6;
    let mut planned = vec![
        PlannedExecutable {
            authorization_id: "exec:binutils-helper:sed-launcher".to_string(),
            source_stage_id: BINUTILS_HELPER_BUILD_STAGE_ID.to_string(),
            path: binutils_root.join("stagex-sed-bridge-launcher"),
            digest_hex: crate::stagex_binutils::SED_BRIDGE_LAUNCHER_BLAKE3.to_string(),
        },
        PlannedExecutable {
            authorization_id: "exec:binutils-helper:configure-utility".to_string(),
            source_stage_id: BINUTILS_HELPER_BUILD_STAGE_ID.to_string(),
            path: binutils_root.join("stagex-configure-utility"),
            digest_hex: crate::stagex_binutils::CONFIGURE_UTILITY_BLAKE3.to_string(),
        },
        PlannedExecutable {
            authorization_id: "exec:binutils-helper:ylwrap-runner".to_string(),
            source_stage_id: BINUTILS_HELPER_BUILD_STAGE_ID.to_string(),
            path: binutils_root.join("stagex-ylwrap-sed-runner"),
            digest_hex: crate::stagex_binutils::YLWRAP_SED_RUNNER_BLAKE3.to_string(),
        },
        PlannedExecutable {
            authorization_id: "exec:binutils-helper:elf-canonicalizer".to_string(),
            source_stage_id: BINUTILS_CANONICALIZER_BUILD_STAGE_ID.to_string(),
            path: binutils_root.join("stagex-elf-local-symbol-canonicalizer"),
            digest_hex: crate::stagex_binutils::ELF_SYMBOL_CANONICALIZER_BLAKE3.to_string(),
        },
        PlannedExecutable {
            authorization_id: "exec:binutils-component:bfd-chew".to_string(),
            source_stage_id: BINUTILS_GENERATOR_BUILD_STAGE_ID.to_string(),
            path: binutils_root.join("source/bfd/doc/chew"),
            digest_hex: crate::stagex_binutils::BINUTILS_BFD_CHEW_BLAKE3.to_string(),
        },
        PlannedExecutable {
            authorization_id: "exec:binutils-smoke:positive".to_string(),
            source_stage_id: BINUTILS_INSTALL_STAGE_ID.to_string(),
            path: binutils_root.join("binutils-runtime-smoke/positive"),
            digest_hex: crate::stagex_binutils::BINUTILS_POSITIVE_SMOKE_BLAKE3.to_string(),
        },
    ];
    planned.extend(crate::stagex_binutils::BINUTILS_GENERATED_EXECUTABLES.iter().map(|(label, relative, digest)| {
        PlannedExecutable {
            authorization_id: format!("exec:binutils-generated:{label}"),
            source_stage_id: BINUTILS_GENERATOR_BUILD_STAGE_ID.to_string(),
            path: binutils_root.join(relative),
            digest_hex: (*digest).to_string(),
        }
    }));
    let install_bin = binutils_root.join("install-destdir/mantle/stagex/binutils-probe-output/bin");
    planned.extend(crate::stagex_binutils::BINUTILS_REQUIRED_TOOLS.iter().map(|(tool, digest)| PlannedExecutable {
        authorization_id: format!("exec:binutils-smoke:{tool}"),
        source_stage_id: BINUTILS_INSTALL_STAGE_ID.to_string(),
        path: install_bin.join(tool),
        digest_hex: (*digest).to_string(),
    }));
    assert_eq!(
        planned.len(),
        crate::stagex_binutils::BINUTILS_REQUIRED_TOOLS.len()
            + crate::stagex_binutils::BINUTILS_GENERATED_EXECUTABLE_COUNT
            + FIXED_PLANNED_EXECUTABLE_COUNT
    );
    assert!(planned.iter().all(|entry| entry.path.is_absolute()));
    planned
}

pub(super) fn additional_planned_binutils_predecessor_executables(
    transition_root: &Path,
    existing: &[PlannedExecutable],
) -> Vec<PlannedExecutable> {
    let paths = BinutilsStagePaths::from_transition_root(transition_root);
    let additional = binutils_component_authorizations(&paths, "binutils-policy")
        .into_iter()
        .filter(|authorization| {
            !existing.iter().any(|planned| {
                planned.path == Path::new(&authorization.absolute_path)
                    && planned.digest_hex == authorization.digest_blake3
            })
        })
        .map(|authorization| PlannedExecutable {
            authorization_id: authorization.id,
            source_stage_id: authorization.source_stage_id,
            path: PathBuf::from(authorization.absolute_path),
            digest_hex: authorization.digest_blake3,
        })
        .collect::<Vec<_>>();
    assert!(!additional.is_empty());
    assert!(additional.iter().all(|entry| entry.path.is_absolute()));
    additional
}

pub(super) fn additional_mes_stage0_planned_executables(stage0_root: &Path) -> Vec<PlannedExecutable> {
    ["stage0-full-mkdir", "stage0-full-cp"]
        .into_iter()
        .map(|artifact_id| {
            let expected = crate::stagex_stage0_full::STAGE0_FULL_EXPECTED_EXECUTABLES
                .iter()
                .find(|expected| expected.artifact_id == artifact_id)
                .expect("Mes Stage0 tool has expected identity");
            PlannedExecutable {
                authorization_id: format!("exec:{artifact_id}"),
                source_stage_id: "stage0-full-extras".to_string(),
                path: stage0_root.join(expected.relative_path),
                digest_hex: expected.digest_blake3.to_string(),
            }
        })
        .collect()
}

fn mes_m2_stage_plans(stage0_root: &Path, mes_root: &Path) -> Vec<StagexStagePlan> {
    vec![
        stage0_stage_plan(
            MES_M2_STAGE_ID,
            &[
                "stage0-full-after-smoke",
                "stage0-kaem",
                "stage0-m1",
                "stage0-hex2",
                "stage0-full-m2-planet",
                "stage0-full-blood-elf",
                "stage0-full-extras",
            ],
            &["stage0-source-bundle", "mes-0.27.1-source", "nyacc-1.00.2-source"],
            &[
                "stage0-kaem",
                "stage0-m1",
                "stage0-hex2",
                "stage0-full-m2-planet",
                "stage0-full-blood-elf",
                "stage0-full-mkdir",
                "stage0-full-cp",
            ],
            &["mes-m2", "mes"],
            vec![
                stage0_authorization(MES_M2_STAGE_ID, stage0_root, "stage0-kaem"),
                stage0_authorization(MES_M2_STAGE_ID, stage0_root, "stage0-m1"),
                stage0_authorization(MES_M2_STAGE_ID, stage0_root, "stage0-hex2"),
                stage0_full_authorization(MES_M2_STAGE_ID, stage0_root, "stage0-full-m2-planet"),
                stage0_full_authorization(MES_M2_STAGE_ID, stage0_root, "stage0-full-blood-elf"),
                stage0_full_authorization(MES_M2_STAGE_ID, stage0_root, "stage0-full-mkdir"),
                stage0_full_authorization(MES_M2_STAGE_ID, stage0_root, "stage0-full-cp"),
            ],
        ),
        stage0_stage_plan(
            MES_M2_SMOKE_STAGE_ID,
            &[MES_M2_STAGE_ID],
            &[],
            &["mes-m2"],
            &["mes-m2-smoke-observation"],
            vec![authorization(
                "exec:mes-m2-smoke:mes-m2",
                &mes_root.join("bin/mes-m2"),
                MES_M2_STAGE_ID,
                crate::stagex_mes::MES_M2_BLAKE3,
            )],
        ),
    ]
}

fn stage0_full_stage_plans(root: &Path) -> Vec<StagexStagePlan> {
    vec![
        stage0_stage_plan(
            "stage0-full-m2-mesoplanet",
            &[
                "stage0-kaem",
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1",
                "stage0-hex2",
            ],
            &["stage0-amd64-answers", "stage0-after-script"],
            &[
                "stage0-kaem",
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1",
                "stage0-hex2",
            ],
            &["stage0-full-m2-mesoplanet"],
            vec![
                stage0_authorization("stage0-full-m2-mesoplanet", root, "stage0-kaem"),
                stage0_authorization("stage0-full-m2-mesoplanet", root, "stage0-m2"),
                stage0_authorization("stage0-full-m2-mesoplanet", root, "stage0-blood-elf-bootstrap"),
                stage0_authorization("stage0-full-m2-mesoplanet", root, "stage0-m1"),
                stage0_authorization("stage0-full-m2-mesoplanet", root, "stage0-hex2"),
            ],
        ),
        stage0_stage_plan(
            "stage0-full-blood-elf",
            &[
                "stage0-full-m2-mesoplanet",
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1",
                "stage0-hex2",
            ],
            &[],
            &["stage0-m2", "stage0-blood-elf-bootstrap", "stage0-m1", "stage0-hex2"],
            &["stage0-full-blood-elf"],
            vec![
                stage0_authorization("stage0-full-blood-elf", root, "stage0-m2"),
                stage0_authorization("stage0-full-blood-elf", root, "stage0-blood-elf-bootstrap"),
                stage0_authorization("stage0-full-blood-elf", root, "stage0-m1"),
                stage0_authorization("stage0-full-blood-elf", root, "stage0-hex2"),
            ],
        ),
        stage0_stage_plan(
            "stage0-full-get-machine",
            &["stage0-full-blood-elf", "stage0-m2", "stage0-m1", "stage0-hex2"],
            &[],
            &["stage0-full-blood-elf", "stage0-m2", "stage0-m1", "stage0-hex2"],
            &["stage0-full-get-machine"],
            vec![
                stage0_authorization("stage0-full-get-machine", root, "stage0-m2"),
                stage0_full_authorization("stage0-full-get-machine", root, "stage0-full-blood-elf"),
                stage0_authorization("stage0-full-get-machine", root, "stage0-m1"),
                stage0_authorization("stage0-full-get-machine", root, "stage0-hex2"),
            ],
        ),
        stage0_stage_plan(
            "stage0-full-m2-planet",
            &[
                "stage0-full-get-machine",
                "stage0-full-blood-elf",
                "stage0-m2",
                "stage0-m1",
                "stage0-hex2",
            ],
            &[],
            &["stage0-full-blood-elf", "stage0-m2", "stage0-m1", "stage0-hex2"],
            &["stage0-full-m2-planet"],
            vec![
                stage0_authorization("stage0-full-m2-planet", root, "stage0-m2"),
                stage0_full_authorization("stage0-full-m2-planet", root, "stage0-full-blood-elf"),
                stage0_authorization("stage0-full-m2-planet", root, "stage0-m1"),
                stage0_authorization("stage0-full-m2-planet", root, "stage0-hex2"),
            ],
        ),
        stage0_stage_plan(
            "stage0-full-extras",
            &[
                "stage0-full-m2-planet",
                "stage0-full-m2-mesoplanet",
                "stage0-full-blood-elf",
                "stage0-m1",
                "stage0-hex2",
                "stage0-kaem",
            ],
            &[],
            &[
                "stage0-full-m2-mesoplanet",
                "stage0-full-m2-planet",
                "stage0-full-blood-elf",
                "stage0-m1",
                "stage0-hex2",
                "stage0-kaem",
            ],
            &[
                "stage0-full-sha256sum",
                "stage0-full-match",
                "stage0-full-mkdir",
                "stage0-full-untar",
                "stage0-full-ungz",
                "stage0-full-unbz2",
                "stage0-full-unxz",
                "stage0-full-catm",
                "stage0-full-cp",
                "stage0-full-chmod",
                "stage0-full-rm",
                "stage0-full-replace",
                "stage0-full-wrap",
            ],
            vec![
                stage0_authorization("stage0-full-extras", root, "stage0-kaem"),
                stage0_full_authorization("stage0-full-extras", root, "stage0-full-m2-mesoplanet"),
                stage0_full_authorization("stage0-full-extras", root, "stage0-full-m2-planet"),
                stage0_full_authorization("stage0-full-extras", root, "stage0-full-blood-elf"),
                stage0_authorization("stage0-full-extras", root, "stage0-m1"),
                stage0_authorization("stage0-full-extras", root, "stage0-hex2"),
            ],
        ),
        stage0_stage_plan(
            "stage0-full-sha256-verify",
            &[
                "stage0-full-extras",
                "stage0-full-m2-mesoplanet",
                "stage0-full-m2-planet",
                "stage0-full-blood-elf",
                "stage0-full-get-machine",
                "stage0-m1",
                "stage0-hex2",
                "stage0-kaem",
            ],
            &[],
            &[
                "stage0-full-sha256sum",
                "stage0-full-blood-elf",
                "stage0-full-catm",
                "stage0-full-chmod",
                "stage0-full-cp",
                "stage0-full-get-machine",
                "stage0-hex2",
                "stage0-kaem",
                "stage0-m1",
                "stage0-full-m2-mesoplanet",
                "stage0-full-m2-planet",
                "stage0-full-match",
                "stage0-full-mkdir",
                "stage0-full-replace",
                "stage0-full-rm",
                "stage0-full-ungz",
                "stage0-full-unbz2",
                "stage0-full-unxz",
                "stage0-full-untar",
            ],
            &["stage0-full-sha256-verification"],
            vec![stage0_full_authorization(
                "stage0-full-sha256-verify",
                root,
                "stage0-full-sha256sum",
            )],
        ),
        stage0_stage_plan(
            "stage0-full-after-smoke",
            &["stage0-full-sha256-verify", "stage0-kaem"],
            &[],
            &["stage0-full-sha256-verification", "stage0-kaem"],
            &["stage0-full-after-observation"],
            vec![stage0_authorization("stage0-full-after-smoke", root, "stage0-kaem")],
        ),
    ]
}

fn stage0_full_authorization(stage_id: &str, root: &Path, artifact_id: &str) -> StagexExecutableAuthorization {
    let expected = crate::stagex_stage0_full::STAGE0_FULL_EXPECTED_EXECUTABLES
        .iter()
        .find(|expected| expected.artifact_id == artifact_id)
        .expect("full Stage0 plan artifact has expected executable identity");
    let source_stage_id = match artifact_id {
        "stage0-full-m2-mesoplanet" => "stage0-full-m2-mesoplanet",
        "stage0-full-m2-planet" => "stage0-full-m2-planet",
        "stage0-full-blood-elf" => "stage0-full-blood-elf",
        _ => "stage0-full-extras",
    };
    authorization(
        &format!("exec:{stage_id}:{artifact_id}"),
        &root.join(expected.relative_path),
        source_stage_id,
        expected.digest_blake3,
    )
}

fn stage0_mini_stage_plans(root: &Path) -> Vec<StagexStagePlan> {
    let source_artifacts = [
        "stage0-source-bundle",
        "stage0-posix-amd64-source",
        "bootstrap-seeds-source",
        "m2-planet-source",
        "m2libc-source",
        "mescc-tools-source",
        "mescc-tools-extra-source",
        "m2-mesoplanet-source",
    ];
    vec![
        stage0_stage_plan(
            "stage0-hex1",
            &[KAEM_MATERIALIZATION_STAGE_ID, HEX0_REPRODUCTION_STAGE_ID],
            &source_artifacts,
            &["kaem-0", "hex0-reproduced"],
            &["stage0-hex0-copy", "stage0-hex1"],
            vec![
                authorization(
                    "exec:stage0-hex1:kaem-0",
                    &root.parent().expect("Stage0 root has parent").join("kaem-0"),
                    KAEM_MATERIALIZATION_STAGE_ID,
                    KAEM_OUTPUT_BLAKE3,
                ),
                stage0_authorization("stage0-hex1", root, "stage0-hex0-copy"),
            ],
        ),
        stage0_stage("stage0-hex2-bootstrap", &["stage0-hex1"], &["stage0-hex1"], &["stage0-hex2-bootstrap"], root, &[
            "stage0-hex1",
        ]),
        stage0_stage("stage0-catm", &["stage0-hex2-bootstrap"], &["stage0-hex2-bootstrap"], &["stage0-catm"], root, &[
            "stage0-hex2-bootstrap",
        ]),
        stage0_stage(
            "stage0-m0",
            &["stage0-catm", "stage0-hex2-bootstrap"],
            &["stage0-catm", "stage0-hex2-bootstrap"],
            &["stage0-m0"],
            root,
            &["stage0-catm", "stage0-hex2-bootstrap"],
        ),
        stage0_stage(
            "stage0-cc-amd64",
            &["stage0-m0", "stage0-catm", "stage0-hex2-bootstrap"],
            &["stage0-m0", "stage0-catm", "stage0-hex2-bootstrap"],
            &["stage0-cc-amd64"],
            root,
            &["stage0-m0", "stage0-catm", "stage0-hex2-bootstrap"],
        ),
        stage0_stage(
            "stage0-m2",
            &["stage0-cc-amd64", "stage0-m0", "stage0-catm", "stage0-hex2-bootstrap"],
            &["stage0-cc-amd64", "stage0-m0", "stage0-catm", "stage0-hex2-bootstrap"],
            &["stage0-m2"],
            root,
            &["stage0-cc-amd64", "stage0-m0", "stage0-catm", "stage0-hex2-bootstrap"],
        ),
        stage0_stage(
            "stage0-blood-elf-bootstrap",
            &["stage0-m2", "stage0-catm", "stage0-m0", "stage0-hex2-bootstrap"],
            &["stage0-m2", "stage0-catm", "stage0-m0", "stage0-hex2-bootstrap"],
            &["stage0-blood-elf-bootstrap"],
            root,
            &["stage0-m2", "stage0-catm", "stage0-m0", "stage0-hex2-bootstrap"],
        ),
        stage0_stage(
            "stage0-m1-bootstrap",
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m0",
                "stage0-catm",
                "stage0-hex2-bootstrap",
            ],
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m0",
                "stage0-catm",
                "stage0-hex2-bootstrap",
            ],
            &["stage0-m1-bootstrap"],
            root,
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m0",
                "stage0-catm",
                "stage0-hex2-bootstrap",
            ],
        ),
        stage0_stage(
            "stage0-hex2-intermediate",
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1-bootstrap",
                "stage0-catm",
                "stage0-hex2-bootstrap",
            ],
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1-bootstrap",
                "stage0-catm",
                "stage0-hex2-bootstrap",
            ],
            &["stage0-hex2-intermediate"],
            root,
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1-bootstrap",
                "stage0-catm",
                "stage0-hex2-bootstrap",
            ],
        ),
        stage0_stage(
            "stage0-m1",
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1-bootstrap",
                "stage0-hex2-intermediate",
            ],
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1-bootstrap",
                "stage0-hex2-intermediate",
            ],
            &["stage0-m1"],
            root,
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1-bootstrap",
                "stage0-hex2-intermediate",
            ],
        ),
        stage0_stage(
            "stage0-hex2",
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1",
                "stage0-hex2-intermediate",
            ],
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1",
                "stage0-hex2-intermediate",
            ],
            &["stage0-hex2"],
            root,
            &[
                "stage0-m2",
                "stage0-blood-elf-bootstrap",
                "stage0-m1",
                "stage0-hex2-intermediate",
            ],
        ),
        stage0_stage(
            "stage0-kaem",
            &["stage0-m2", "stage0-blood-elf-bootstrap", "stage0-m1", "stage0-hex2"],
            &["stage0-m2", "stage0-blood-elf-bootstrap", "stage0-m1", "stage0-hex2"],
            &["stage0-kaem"],
            root,
            &["stage0-m2", "stage0-blood-elf-bootstrap", "stage0-m1", "stage0-hex2"],
        ),
    ]
}

fn stage0_stage(
    stage_id: &str,
    predecessors: &[&str],
    inputs: &[&str],
    outputs: &[&str],
    root: &Path,
    executable_artifact_ids: &[&str],
) -> StagexStagePlan {
    let authorizations = executable_artifact_ids
        .iter()
        .map(|artifact_id| stage0_authorization(stage_id, root, artifact_id))
        .collect();
    stage0_stage_plan(stage_id, predecessors, &[], inputs, outputs, authorizations)
}

fn stage0_stage_plan(
    stage_id: &str,
    predecessors: &[&str],
    sources: &[&str],
    inputs: &[&str],
    outputs: &[&str],
    executable_authorizations: Vec<StagexExecutableAuthorization>,
) -> StagexStagePlan {
    StagexStagePlan {
        id: stage_id.to_string(),
        immediate_predecessor_stage_ids: predecessors.iter().map(|value| (*value).to_string()).collect(),
        source_artifact_ids: sources.iter().map(|value| (*value).to_string()).collect(),
        input_artifact_ids: inputs.iter().map(|value| (*value).to_string()).collect(),
        output_artifact_ids: outputs.iter().map(|value| (*value).to_string()).collect(),
        executable_authorizations,
        timeout_ms_max: STAGE0_STAGE_TIMEOUT_MS,
        output_bytes_max: GENERATED_EXECUTABLE_MAX_BYTES,
        parallel_job_count_max: STAGE_JOB_COUNT,
    }
}

fn stage0_authorization(stage_id: &str, root: &Path, artifact_id: &str) -> StagexExecutableAuthorization {
    let expected = crate::stagex_stage0::STAGE0_EXPECTED_EXECUTABLES
        .iter()
        .find(|expected| expected.artifact_id == artifact_id)
        .expect("Stage0 plan artifact has expected executable identity");
    authorization(
        &format!("exec:{stage_id}:{artifact_id}"),
        &root.join(expected.relative_path),
        expected.source_stage_id,
        expected.digest_blake3,
    )
}

pub(super) fn promotion_stage_ids(plan: &StagexMaterializationPlan) -> Vec<String> {
    let mut source_stage_ids = BTreeSet::new();
    for stage in &plan.stages {
        for authorization in &stage.executable_authorizations {
            if authorization.source_stage_id != STAGEX_SEED_SOURCE_STAGE_ID {
                source_stage_ids.insert(authorization.source_stage_id.clone());
            }
        }
    }
    source_stage_ids.into_iter().collect()
}

fn binutils_stage_plans(transition_root: &Path) -> Vec<StagexStagePlan> {
    let paths = BinutilsStagePaths::from_transition_root(transition_root);
    let source_artifacts = crate::stagex_binutils::source_artifact_digests()
        .into_iter()
        .map(|(artifact_id, _)| artifact_id)
        .collect::<Vec<_>>();
    let canonicalizer_outputs = vec!["binutils-elf-symbol-canonicalizer".to_string()];
    let helper_outputs = vec![
        "binutils-sed-bridge-launcher".to_string(),
        "binutils-configure-utility".to_string(),
        "binutils-ylwrap-runner".to_string(),
    ];
    let generator_outputs = vec![
        "binutils-bfd-chew".to_string(),
        "binutils-configure-probe-executables".to_string(),
    ];
    let mut component_outputs = crate::stagex_binutils::BINUTILS_COMPONENT_ARTIFACT_IDS
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    component_outputs.push("binutils-generated-sources".to_string());
    let mut install_outputs = crate::stagex_binutils::BINUTILS_REQUIRED_TOOLS
        .iter()
        .map(|(tool, _)| format!("binutils-installed-{tool}"))
        .collect::<Vec<_>>();
    install_outputs.push("binutils-positive-smoke-executable".to_string());
    let smoke_outputs = vec!["binutils-runtime-smoke".to_string()];
    assert!(transition_root.is_absolute());
    assert_eq!(install_outputs.len(), crate::stagex_binutils::BINUTILS_REQUIRED_TOOLS.len() + 1);
    vec![
        binutils_canonicalizer_stage(&paths, &source_artifacts, &canonicalizer_outputs),
        binutils_helper_stage(&paths, &source_artifacts, &canonicalizer_outputs, &helper_outputs),
        binutils_generator_stage(&paths, &source_artifacts, &helper_outputs, &generator_outputs),
        binutils_component_stage(&paths, &source_artifacts, &generator_outputs, &component_outputs),
        binutils_install_stage(&paths, &component_outputs, &install_outputs),
        binutils_install_smoke_stage(&paths, &install_outputs, &smoke_outputs),
    ]
}

fn binutils_canonicalizer_stage(
    paths: &BinutilsStagePaths,
    source_artifacts: &[&str],
    canonicalizer_outputs: &[String],
) -> StagexStagePlan {
    let stage = mes_stage_plan(
        BINUTILS_CANONICALIZER_BUILD_STAGE_ID,
        &[
            TCC_MUSL_V2_BUILD_STAGE_ID,
            TCC_MUSL_V2_SMOKE_STAGE_ID,
            MUSL_NATIVE_BUILD_STAGE_ID,
        ],
        source_artifacts,
        &[
            "tcc-musl-v2",
            "musl-native-libc",
            "musl-native-crt1",
            "musl-native-headers",
        ],
        canonicalizer_outputs,
        vec![authorization(
            "exec:binutils-canonicalizer:tcc-musl-v2",
            &paths.tcc,
            TCC_MUSL_V2_BUILD_STAGE_ID,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
        )],
    );
    assert_eq!(stage.id, BINUTILS_CANONICALIZER_BUILD_STAGE_ID);
    assert_eq!(stage.executable_authorizations.len(), 1);
    stage
}

fn binutils_helper_stage(
    paths: &BinutilsStagePaths,
    source_artifacts: &[&str],
    canonicalizer_outputs: &[String],
    helper_outputs: &[String],
) -> StagexStagePlan {
    let mut authorizations = vec![
        authorization(
            "exec:binutils-helper:tcc-musl-v2",
            &paths.tcc,
            TCC_MUSL_V2_BUILD_STAGE_ID,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
        ),
        authorization(
            "exec:binutils-helper:bash-full",
            &paths.bash,
            BASH_FULL_BUILD_STAGE_ID,
            crate::stagex_bash_full::BASH_FULL_BINARY_BLAKE3,
        ),
    ];
    for tool in ["cat", "chmod", "mkdir", "rm", "wc"] {
        authorizations.push(binutils_coreutils_authorization(paths, BINUTILS_HELPER_BUILD_STAGE_ID, tool));
    }
    authorizations.push(binutils_generated_authorization(
        paths,
        BINUTILS_HELPER_BUILD_STAGE_ID,
        BINUTILS_CANONICALIZER_BUILD_STAGE_ID,
        "elf-canonicalizer",
        "stagex-elf-local-symbol-canonicalizer",
        crate::stagex_binutils::ELF_SYMBOL_CANONICALIZER_BLAKE3,
    ));
    let stage = mes_stage_plan(
        BINUTILS_HELPER_BUILD_STAGE_ID,
        &[
            BINUTILS_CANONICALIZER_BUILD_STAGE_ID,
            BASH_FULL_BUILD_STAGE_ID,
            BASH_FULL_SMOKE_STAGE_ID,
            TCC_MUSL_V2_BUILD_STAGE_ID,
            TCC_MUSL_V2_SMOKE_STAGE_ID,
            COREUTILS_BUILD_STAGE_ID,
            COREUTILS_SMOKE_STAGE_ID,
        ],
        source_artifacts,
        &binutils_helper_inputs(canonicalizer_outputs),
        helper_outputs,
        authorizations,
    );
    assert_eq!(stage.id, BINUTILS_HELPER_BUILD_STAGE_ID);
    assert!(!stage.executable_authorizations.is_empty());
    stage
}

fn binutils_helper_inputs(canonicalizer_outputs: &[String]) -> Vec<&str> {
    let mut inputs = canonicalizer_outputs.iter().map(String::as_str).collect::<Vec<_>>();
    inputs.extend([
        "bash-2.05b-full",
        "tcc-musl-v2",
        "coreutils-cat",
        "coreutils-chmod",
        "coreutils-mkdir",
        "coreutils-rm",
        "coreutils-wc",
    ]);
    assert!(!inputs.is_empty());
    assert!(inputs.iter().all(|input| !input.is_empty()));
    inputs
}

fn binutils_helper_executable_authorizations(
    paths: &BinutilsStagePaths,
    consumer_stage_id: &str,
) -> Vec<StagexExecutableAuthorization> {
    let authorizations = vec![
        binutils_generated_authorization(
            paths,
            consumer_stage_id,
            BINUTILS_HELPER_BUILD_STAGE_ID,
            "sed-launcher",
            "stagex-sed-bridge-launcher",
            crate::stagex_binutils::SED_BRIDGE_LAUNCHER_BLAKE3,
        ),
        binutils_generated_authorization(
            paths,
            consumer_stage_id,
            BINUTILS_HELPER_BUILD_STAGE_ID,
            "configure-utility",
            "stagex-configure-utility",
            crate::stagex_binutils::CONFIGURE_UTILITY_BLAKE3,
        ),
        binutils_generated_authorization(
            paths,
            consumer_stage_id,
            BINUTILS_HELPER_BUILD_STAGE_ID,
            "ylwrap-runner",
            "stagex-ylwrap-sed-runner",
            crate::stagex_binutils::YLWRAP_SED_RUNNER_BLAKE3,
        ),
        binutils_generated_authorization(
            paths,
            consumer_stage_id,
            BINUTILS_CANONICALIZER_BUILD_STAGE_ID,
            "elf-canonicalizer",
            "stagex-elf-local-symbol-canonicalizer",
            crate::stagex_binutils::ELF_SYMBOL_CANONICALIZER_BLAKE3,
        ),
    ];
    assert!(!authorizations.is_empty());
    assert!(authorizations.iter().all(|authorization| authorization.id.contains(consumer_stage_id)));
    authorizations
}

fn binutils_component_inputs(helper_outputs: &[String]) -> Vec<&str> {
    let mut inputs = helper_outputs.iter().map(String::as_str).collect::<Vec<_>>();
    inputs.extend([
        "binutils-elf-symbol-canonicalizer",
        "bash-2.05b-full",
        "tcc-musl-v2",
        "sed-4.0.9",
        "grep-2.4-runner",
        "diffutils-diff-2.7",
        "diffutils-cmp-2.7",
        "gawk-3.0.4",
        "m4-1.4.7",
        "bison-2.3",
        "flex-2.6.4",
        "make-3.82",
    ]);
    inputs.extend(crate::stagex_coreutils::COREUTILS_EXPECTED_OUTPUTS.iter().map(|expected| expected.artifact_id));
    assert!(!inputs.is_empty());
    assert!(inputs.iter().all(|input| !input.is_empty()));
    inputs
}

fn binutils_generator_stage(
    paths: &BinutilsStagePaths,
    source_artifacts: &[&str],
    helper_outputs: &[String],
    generator_outputs: &[String],
) -> StagexStagePlan {
    let mut authorizations = binutils_component_authorizations(paths, BINUTILS_GENERATOR_BUILD_STAGE_ID);
    authorizations.extend(binutils_helper_executable_authorizations(paths, BINUTILS_GENERATOR_BUILD_STAGE_ID));
    let stage = mes_stage_plan(
        BINUTILS_GENERATOR_BUILD_STAGE_ID,
        &[
            BINUTILS_CANONICALIZER_BUILD_STAGE_ID,
            BINUTILS_HELPER_BUILD_STAGE_ID,
            BASH_FULL_BUILD_STAGE_ID,
            TCC_MUSL_V2_BUILD_STAGE_ID,
            SED_BUILD_STAGE_ID,
            GREP_BUILD_STAGE_ID,
            DIFFUTILS_BUILD_STAGE_ID,
            GAWK_BUILD_STAGE_ID,
            M4_BUILD_STAGE_ID,
            BISON_BUILD_STAGE_ID,
            FLEX_BUILD_STAGE_ID,
            MAKE_BUILD_STAGE_ID,
            COREUTILS_BUILD_STAGE_ID,
            COREUTILS_SMOKE_STAGE_ID,
        ],
        source_artifacts,
        &binutils_component_inputs(helper_outputs),
        generator_outputs,
        authorizations,
    );
    assert_eq!(stage.id, BINUTILS_GENERATOR_BUILD_STAGE_ID);
    assert!(!stage.executable_authorizations.is_empty());
    stage
}

fn binutils_component_stage(
    paths: &BinutilsStagePaths,
    source_artifacts: &[&str],
    generator_outputs: &[String],
    component_outputs: &[String],
) -> StagexStagePlan {
    let mut authorizations = binutils_component_authorizations(paths, BINUTILS_COMPONENT_BUILD_STAGE_ID);
    authorizations.push(binutils_generated_authorization(
        paths,
        BINUTILS_COMPONENT_BUILD_STAGE_ID,
        BINUTILS_GENERATOR_BUILD_STAGE_ID,
        "bfd-chew",
        "source/bfd/doc/chew",
        crate::stagex_binutils::BINUTILS_BFD_CHEW_BLAKE3,
    ));
    authorizations.extend(binutils_helper_executable_authorizations(paths, BINUTILS_COMPONENT_BUILD_STAGE_ID));
    authorizations.extend(binutils_generated_executable_authorizations(paths, BINUTILS_COMPONENT_BUILD_STAGE_ID));
    let generator_inputs = generator_outputs.iter().map(String::as_str).collect::<Vec<_>>();
    let stage = mes_stage_plan(
        BINUTILS_COMPONENT_BUILD_STAGE_ID,
        &[BINUTILS_GENERATOR_BUILD_STAGE_ID],
        source_artifacts,
        &generator_inputs,
        component_outputs,
        authorizations,
    );
    assert_eq!(stage.id, BINUTILS_COMPONENT_BUILD_STAGE_ID);
    assert!(!stage.executable_authorizations.is_empty());
    stage
}

fn binutils_install_stage(
    paths: &BinutilsStagePaths,
    component_outputs: &[String],
    install_outputs: &[String],
) -> StagexStagePlan {
    let mut authorizations = binutils_component_authorizations(paths, BINUTILS_INSTALL_STAGE_ID);
    authorizations.extend(binutils_helper_executable_authorizations(paths, BINUTILS_INSTALL_STAGE_ID));
    let component_inputs = component_outputs.iter().map(String::as_str).collect::<Vec<_>>();
    let stage = mes_stage_plan(
        BINUTILS_INSTALL_STAGE_ID,
        &[BINUTILS_COMPONENT_BUILD_STAGE_ID],
        &[],
        &component_inputs,
        install_outputs,
        authorizations,
    );
    assert_eq!(stage.id, BINUTILS_INSTALL_STAGE_ID);
    assert!(!stage.executable_authorizations.is_empty());
    stage
}

fn binutils_install_smoke_stage(
    paths: &BinutilsStagePaths,
    install_outputs: &[String],
    smoke_outputs: &[String],
) -> StagexStagePlan {
    let install_bin = paths.runtime.join("install-destdir/mantle/stagex/binutils-probe-output/bin");
    let mut authorizations = BINUTILS_INSTALL_SMOKE_EXECUTED_TOOL_NAMES
        .iter()
        .map(|tool| {
            let digest = crate::stagex_binutils::BINUTILS_REQUIRED_TOOLS
                .iter()
                .find(|(required, _)| required == tool)
                .map(|(_, digest)| *digest)
                .expect("executed binutils smoke tool has a required identity");
            authorization(
                &format!("exec:{BINUTILS_INSTALL_SMOKE_STAGE_ID}:{tool}"),
                &install_bin.join(tool),
                BINUTILS_INSTALL_STAGE_ID,
                digest,
            )
        })
        .collect::<Vec<_>>();
    authorizations.push(binutils_generated_authorization(
        paths,
        BINUTILS_INSTALL_SMOKE_STAGE_ID,
        BINUTILS_INSTALL_STAGE_ID,
        "positive",
        "binutils-runtime-smoke/positive",
        crate::stagex_binutils::BINUTILS_POSITIVE_SMOKE_BLAKE3,
    ));
    let install_inputs = install_outputs.iter().map(String::as_str).collect::<Vec<_>>();
    let stage = mes_stage_plan(
        BINUTILS_INSTALL_SMOKE_STAGE_ID,
        &[BINUTILS_INSTALL_STAGE_ID],
        &[],
        &install_inputs,
        smoke_outputs,
        authorizations,
    );
    assert_eq!(stage.id, BINUTILS_INSTALL_SMOKE_STAGE_ID);
    assert!(!stage.executable_authorizations.is_empty());
    stage
}

fn binutils_generated_executable_authorizations(
    paths: &BinutilsStagePaths,
    consumer_stage_id: &str,
) -> Vec<StagexExecutableAuthorization> {
    let authorizations = crate::stagex_binutils::BINUTILS_GENERATED_EXECUTABLES
        .iter()
        .map(|(label, relative, digest)| {
            binutils_generated_authorization(
                paths,
                consumer_stage_id,
                BINUTILS_GENERATOR_BUILD_STAGE_ID,
                label,
                relative,
                digest,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(authorizations.len(), crate::stagex_binutils::BINUTILS_GENERATED_EXECUTABLE_COUNT);
    assert!(
        authorizations
            .iter()
            .all(|authorization| authorization.source_stage_id == BINUTILS_GENERATOR_BUILD_STAGE_ID)
    );
    authorizations
}

pub(super) fn binutils_component_authorizations(
    paths: &BinutilsStagePaths,
    consumer_stage_id: &str,
) -> Vec<StagexExecutableAuthorization> {
    let mut authorizations = vec![
        authorization(
            &format!("exec:{consumer_stage_id}:tcc-musl-v2"),
            &paths.tcc,
            TCC_MUSL_V2_BUILD_STAGE_ID,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
        ),
        authorization(
            &format!("exec:{consumer_stage_id}:bash-full"),
            &paths.bash,
            BASH_FULL_BUILD_STAGE_ID,
            crate::stagex_bash_full::BASH_FULL_BINARY_BLAKE3,
        ),
        authorization(
            &format!("exec:{consumer_stage_id}:sed"),
            &paths.sed,
            SED_BUILD_STAGE_ID,
            crate::stagex_sed::SED_FINAL_BLAKE3,
        ),
        authorization(
            &format!("exec:{consumer_stage_id}:grep"),
            &paths.grep,
            GREP_BUILD_STAGE_ID,
            crate::stagex_grep::GREP_RUNNER_BLAKE3,
        ),
        authorization(
            &format!("exec:{consumer_stage_id}:diff"),
            &paths.diff,
            DIFFUTILS_BUILD_STAGE_ID,
            crate::stagex_diffutils::DIFFUTILS_DIFF_BLAKE3,
        ),
        authorization(
            &format!("exec:{consumer_stage_id}:cmp"),
            &paths.cmp,
            DIFFUTILS_BUILD_STAGE_ID,
            crate::stagex_diffutils::DIFFUTILS_CMP_BLAKE3,
        ),
        authorization(
            &format!("exec:{consumer_stage_id}:gawk"),
            &paths.gawk,
            GAWK_BUILD_STAGE_ID,
            crate::stagex_gawk::GAWK_BINARY_BLAKE3,
        ),
        authorization(
            &format!("exec:{consumer_stage_id}:m4"),
            &paths.m4,
            M4_BUILD_STAGE_ID,
            crate::stagex_m4::M4_FINAL_BLAKE3,
        ),
        authorization(
            &format!("exec:{consumer_stage_id}:bison"),
            &paths.bison,
            BISON_BUILD_STAGE_ID,
            crate::stagex_bison::BISON_BINARY_BLAKE3,
        ),
        authorization(
            &format!("exec:{consumer_stage_id}:flex"),
            &paths.flex,
            FLEX_BUILD_STAGE_ID,
            crate::stagex_flex::FLEX_BINARY_BLAKE3,
        ),
        authorization(
            &format!("exec:{consumer_stage_id}:make"),
            &paths.make,
            MAKE_BUILD_STAGE_ID,
            crate::stagex_make::MAKE_FINAL_BLAKE3,
        ),
    ];
    authorizations.extend(
        binutils_coreutils_tool_digests()
            .into_iter()
            .map(|(tool, _)| binutils_coreutils_authorization(paths, consumer_stage_id, tool)),
    );
    assert!(!authorizations.is_empty());
    assert!(authorizations.iter().all(|entry| Path::new(&entry.absolute_path).is_absolute()));
    authorizations
}

fn binutils_coreutils_tool_digests() -> Vec<(&'static str, &'static str)> {
    let tools = BINUTILS_EXECUTED_COREUTILS_TOOL_NAMES
        .iter()
        .map(|tool| {
            let expected = crate::stagex_coreutils::COREUTILS_EXPECTED_OUTPUTS
                .iter()
                .find(|expected| expected.artifact_id.strip_prefix("coreutils-") == Some(*tool))
                .expect("executed coreutils tool has a protected identity");
            (*tool, expected.digest_blake3)
        })
        .collect::<Vec<_>>();
    assert_eq!(tools.len(), BINUTILS_EXECUTED_COREUTILS_TOOL_NAMES.len());
    assert!(tools.iter().all(|(tool, digest)| !tool.is_empty() && !digest.is_empty()));
    tools
}

fn binutils_coreutils_authorization(
    paths: &BinutilsStagePaths,
    consumer_stage_id: &str,
    tool: &str,
) -> StagexExecutableAuthorization {
    let digest = binutils_coreutils_tool_digests()
        .into_iter()
        .find(|(name, _)| *name == tool)
        .map(|(_, digest)| digest)
        .expect("binutils coreutils tool has a protected identity");
    authorization(
        &format!("exec:{consumer_stage_id}:coreutils-{tool}"),
        &paths.coreutils_bin.join(tool),
        COREUTILS_BUILD_STAGE_ID,
        digest,
    )
}

fn binutils_generated_authorization(
    paths: &BinutilsStagePaths,
    consumer_stage_id: &str,
    source_stage_id: &str,
    label: &str,
    relative_path: &str,
    digest: &str,
) -> StagexExecutableAuthorization {
    authorization(
        &format!("exec:{consumer_stage_id}:{label}"),
        &paths.runtime.join(relative_path),
        source_stage_id,
        digest,
    )
}

fn bash_full_stage_plans(
    tcc_musl_v2_root: &Path,
    musl_native_root: &Path,
    make_root: &Path,
    bash_root: &Path,
    bash_full_root: &Path,
) -> Vec<StagexStagePlan> {
    let compiler = tcc_musl_v2_root.join("output/bin/tcc-0.9.27-musl-v2");
    let make = make_root.join("output/bin/make");
    let generator = bash_full_root.join("bash-2.05b-full/builtins/stagex-full-mkbuiltins");
    let bash = bash_full_root.join("output/bin/bash-full");
    let smoke_outputs = crate::stagex_bash_full::BASH_FULL_EXPECTED_OUTPUTS
        .iter()
        .filter(|output| output.artifact_id != "bash-2.05b-full")
        .map(|output| output.artifact_id.to_string())
        .collect::<Vec<_>>();
    assert!(musl_native_root.join("output/lib/libc.a").is_absolute());
    assert!(bash_root.join("bash-2.05b").is_absolute());
    vec![
        bash_full_generator_build_stage(&compiler),
        bash_full_generator_run_stage(&generator),
        bash_full_build_stage(&compiler),
        bash_full_smoke_stage(&bash, &make, &smoke_outputs),
    ]
}

fn bash_full_generator_build_stage(compiler: &Path) -> StagexStagePlan {
    let stage = mes_stage_plan(
        BASH_FULL_GENERATOR_BUILD_STAGE_ID,
        &[
            FLEX_SMOKE_STAGE_ID,
            BASH_BUILD_STAGE_ID,
            BASH_SMOKE_STAGE_ID,
            MUSL_NATIVE_BUILD_STAGE_ID,
            MUSL_NATIVE_SMOKE_STAGE_ID,
            TCC_MUSL_V2_BUILD_STAGE_ID,
            TCC_MUSL_V2_SMOKE_STAGE_ID,
        ],
        &[],
        &[
            "bash-configured-source",
            "tcc-musl-v2",
            "musl-native-libc",
            "musl-native-headers",
        ],
        &[crate::stagex_bash_full::BASH_FULL_GENERATOR_ARTIFACT_ID.to_string()],
        vec![authorization(
            "exec:bash-full-generator-materialization:tcc-musl-v2",
            compiler,
            TCC_MUSL_V2_BUILD_STAGE_ID,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
        )],
    );
    assert_eq!(stage.id, BASH_FULL_GENERATOR_BUILD_STAGE_ID);
    assert_eq!(stage.executable_authorizations.len(), 1);
    stage
}

fn bash_full_generator_run_stage(generator: &Path) -> StagexStagePlan {
    let stage = mes_stage_plan(
        BASH_FULL_GENERATOR_RUN_STAGE_ID,
        &[BASH_FULL_GENERATOR_BUILD_STAGE_ID, BASH_BUILD_STAGE_ID],
        &[],
        &[
            crate::stagex_bash_full::BASH_FULL_GENERATOR_ARTIFACT_ID,
            "bash-configured-source",
        ],
        &[crate::stagex_bash_full::BASH_FULL_GENERATED_TREE_ARTIFACT_ID.to_string()],
        vec![authorization(
            "exec:bash-full-generator-execution:mkbuiltins",
            generator,
            BASH_FULL_GENERATOR_BUILD_STAGE_ID,
            crate::stagex_bash_full::BASH_FULL_GENERATOR_BLAKE3,
        )],
    );
    assert_eq!(stage.id, BASH_FULL_GENERATOR_RUN_STAGE_ID);
    assert_eq!(stage.executable_authorizations.len(), 1);
    stage
}

fn bash_full_build_stage(compiler: &Path) -> StagexStagePlan {
    let stage = mes_stage_plan(
        BASH_FULL_BUILD_STAGE_ID,
        &[
            BASH_FULL_GENERATOR_RUN_STAGE_ID,
            BASH_BUILD_STAGE_ID,
            MUSL_NATIVE_BUILD_STAGE_ID,
            MUSL_NATIVE_SMOKE_STAGE_ID,
            TCC_MUSL_V2_BUILD_STAGE_ID,
            TCC_MUSL_V2_SMOKE_STAGE_ID,
        ],
        &[],
        &[
            crate::stagex_bash_full::BASH_FULL_GENERATED_TREE_ARTIFACT_ID,
            "bash-configured-source",
            "tcc-musl-v2",
            "musl-native-libc",
            "musl-native-headers",
            "musl-native-crt1",
        ],
        &[
            crate::stagex_bash_full::BASH_FULL_CONFIGURED_SOURCE_ARTIFACT_ID.to_string(),
            "bash-2.05b-full".to_string(),
        ],
        vec![authorization(
            "exec:bash-full-materialization:tcc-musl-v2",
            compiler,
            TCC_MUSL_V2_BUILD_STAGE_ID,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
        )],
    );
    assert_eq!(stage.id, BASH_FULL_BUILD_STAGE_ID);
    assert_eq!(stage.executable_authorizations.len(), 1);
    stage
}

fn bash_full_smoke_stage(bash: &Path, make: &Path, smoke_outputs: &[String]) -> StagexStagePlan {
    const EXPECTED_AUTHORIZATION_COUNT: usize = 2;
    let stage = mes_stage_plan(
        BASH_FULL_SMOKE_STAGE_ID,
        &[BASH_FULL_BUILD_STAGE_ID, MAKE_BUILD_STAGE_ID, MAKE_SMOKE_STAGE_ID],
        &[],
        &["bash-2.05b-full", "make-3.82"],
        smoke_outputs,
        vec![
            authorization(
                "exec:bash-full-smoke:bash-full",
                bash,
                BASH_FULL_BUILD_STAGE_ID,
                crate::stagex_bash_full::BASH_FULL_BINARY_BLAKE3,
            ),
            authorization(
                "exec:bash-full-smoke:make",
                make,
                MAKE_BUILD_STAGE_ID,
                crate::stagex_make::MAKE_FINAL_BLAKE3,
            ),
        ],
    );
    assert_eq!(stage.id, BASH_FULL_SMOKE_STAGE_ID);
    assert_eq!(stage.executable_authorizations.len(), EXPECTED_AUTHORIZATION_COUNT);
    stage
}

fn transition_stage_plan(
    id: &str,
    predecessors: &[&str],
    sources: &[&str],
    inputs: &[&str],
    outputs: &[&str],
    authorization: StagexExecutableAuthorization,
) -> StagexStagePlan {
    StagexStagePlan {
        id: id.to_string(),
        immediate_predecessor_stage_ids: predecessors.iter().map(|value| (*value).to_string()).collect(),
        source_artifact_ids: sources.iter().map(|value| (*value).to_string()).collect(),
        input_artifact_ids: inputs.iter().map(|value| (*value).to_string()).collect(),
        output_artifact_ids: outputs.iter().map(|value| (*value).to_string()).collect(),
        executable_authorizations: vec![authorization],
        timeout_ms_max: STAGE_TIMEOUT_MS,
        output_bytes_max: GENERATED_EXECUTABLE_MAX_BYTES,
        parallel_job_count_max: STAGE_JOB_COUNT,
    }
}

fn authorization(
    id: &str,
    absolute_path: &Path,
    source_stage_id: &str,
    digest_blake3: &str,
) -> StagexExecutableAuthorization {
    StagexExecutableAuthorization {
        id: id.to_string(),
        absolute_path: absolute_path.display().to_string(),
        role: "stagex-transition-runner".to_string(),
        source_stage_id: source_stage_id.to_string(),
        digest_blake3: digest_blake3.to_string(),
    }
}
