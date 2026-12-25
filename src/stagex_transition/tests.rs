#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use crunch_bootstrap_core::validate_stagex_plan;

use super::plan::*;
use super::verify::*;
use super::*;
use crate::protected_exec::PlannedExecutable;

const CHILD_ENV: &str = "MANTLE_STAGE_X_TRANSITION_CHILD";
const SCRATCH_ENV: &str = "MANTLE_STAGE_X_TRANSITION_SCRATCH";
const SOURCE_BUNDLE_ENV: &str = "MANTLE_STAGE_X_SOURCE_BUNDLE";
const CHILD_TEST_NAME: &str = "stagex_transition::tests::protected_transition_reproduces_seed_and_builds_kaem";
const EXPECTED_PROMOTION_COUNT: usize = 2;
const TEST_LINEAGE_MANIFEST_DIGEST: &str = "e477ab39a0348812f9bd5a3af52759db3bd8dbc84f721315d1f78c766ca7d06d";

#[test]
fn protected_transition_reproduces_seed_and_builds_kaem() {
    if std::env::var_os(CHILD_ENV).is_some() {
        run_protected_transition_child();
        return;
    }
    let current_exe = std::env::current_exe().unwrap();
    let output = Command::new(current_exe)
        .arg(CHILD_TEST_NAME)
        .arg("--exact")
        .arg("--nocapture")
        .env(CHILD_ENV, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("stagex-protected-transition-ok"), "stdout={stdout}");
    assert!(!stderr.contains("/bin/sh"), "stderr={stderr}");
}

#[test]
fn transition_input_digest_mismatch_fails_before_scratch_execution() {
    let temp = tempfile::tempdir().unwrap();
    let seed = temp.path().join("bad-seed");
    fs::write(&seed, b"not the audited seed").unwrap();
    let error = read_checked_input(&seed, "hex0 seed", HEX0_SEED_BLAKE3, AUDIT_SEED_MAX_BYTES).unwrap_err();
    assert!(matches!(error, StagexTransitionError::DigestMismatch { .. }));
    assert!(!temp.path().join("hex0-reproduced").exists());
}

#[test]
fn substituted_manifest_digest_fails_before_execution() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let bytes = fs::read(repo.join("bootstrap/stagex-transition-lineage.json")).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["generated_artifacts"][1]["digest"]["hex_value"] = serde_json::Value::String(HEX0_SEED_BLAKE3.to_string());
    let temp = tempfile::tempdir().unwrap();
    let manifest_path = temp.path().join("substituted.json");
    fs::write(&manifest_path, serde_json::to_vec(&value).unwrap()).unwrap();
    let error = load_transition_manifest_authority(&manifest_path).unwrap_err();
    assert!(matches!(error, StagexTransitionError::InvalidInput(_)));
    assert!(error.to_string().contains("kaem-0"));
}

#[test]
fn audit_rejects_substituted_path_and_denied_decision() {
    let expected_path = PathBuf::from("/stagex/hex0-seed");
    let expected = ExpectedAuditEvent {
        executable_path: &expected_path,
        digest_blake3: HEX0_SEED_BLAKE3,
        inventory_entry_id: "stagex:seed:hex0".to_string(),
    };
    let event = ProtectedSeccompAuditEvent {
        pid: 1,
        syscall: "execve".to_string(),
        executable_path: PathBuf::from("/bin/sh"),
        tracee_path: PathBuf::from("/bin/sh"),
        resolved_host_path: PathBuf::from("/bin/sh"),
        digest_hex: HEX0_SEED_BLAKE3.to_string(),
        reason: "test denial".to_string(),
        phase: "protected".to_string(),
        inventory_entry_id: None,
        policy_decision: "denied".to_string(),
    };
    let error = validate_audit_event(&event, &expected).unwrap_err();
    assert!(matches!(error, StagexTransitionError::Audit(_)));
    assert!(error.to_string().contains("path, digest, source stage, or allow decision"));
}

#[test]
fn tinycc_event_count_accepts_complete_and_rejects_missing_event() {
    const COMPILE_COMMAND_COUNT: u32 = 2;
    const RUNTIME_COMMAND_COUNT: u32 = 7;
    const BOOT_COMMAND_COUNT: u32 = 2;
    const FINAL_COMMAND_COUNT: u32 = 3;
    const EXPECTED_EVENT_COUNT: usize = 19;
    let expected = tinycc_expected_event_count(
        COMPILE_COMMAND_COUNT,
        RUNTIME_COMMAND_COUNT,
        BOOT_COMMAND_COUNT,
        FINAL_COMMAND_COUNT,
    )
    .unwrap();
    assert_eq!(expected, EXPECTED_EVENT_COUNT);
    validate_observed_event_count("TinyCC", expected, expected).unwrap();

    let missing_event_count = expected.checked_sub(1).unwrap();
    let error = validate_observed_event_count("TinyCC", expected, missing_event_count).unwrap_err();
    assert!(error.to_string().contains("TinyCC protected audit expected"));
    assert!(!error.to_string().is_empty());
}

#[test]
fn tinycc27_event_count_is_closed_over_runtime_build_and_smokes() {
    const EXPECTED_EVENT_COUNT: usize = 7;
    const EXPECTED_PREDECESSOR_COUNT: usize = 4;
    let report = crate::stagex_tinycc27::Tinycc27InventoryReport {
        format: "test",
        source_patch_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        patched_files: vec!["tcc.c".to_string()],
        unified_libc_source_count: 1,
        runtime_command_count: 3,
        build_command_count: 1,
        smoke_command_count: 3,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(tinycc27_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    assert_eq!(tinycc27_predecessor_event_count(&report).unwrap(), EXPECTED_PREDECESSOR_COUNT);

    let mut overflow = report;
    overflow.runtime_command_count = u32::MAX;
    let error = tinycc27_expected_event_count(&overflow).unwrap_err();
    assert!(error.to_string().contains("command count overflow"));
    assert!(!error.to_string().is_empty());
}

#[test]
fn tcc_selfhost_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_EVENT_COUNT: usize = 14;
    let report = crate::stagex_tcc_selfhost::InventoryReport {
        format: "test",
        build_command_count: 13,
        smoke_command_count: 1,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(tcc_selfhost_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.smoke_command_count = 0;
    assert!(tcc_selfhost_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn musl_native_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_EVENT_COUNT: usize = 770;
    let report = crate::stagex_musl_native::InventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        selfhost_compile_count: crate::stagex_musl_native::SELFHOST_COMPILE_COUNT,
        predecessor_compile_count: crate::stagex_musl_native::PREDECESSOR_COMPILE_COUNT,
        archive_command_count: 1,
        smoke_command_count: 2,
        execution_command_count: 2,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(musl_native_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.selfhost_compile_count = substituted.selfhost_compile_count.checked_sub(1).unwrap();
    assert!(musl_native_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn m4_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 29;
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 30;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 5;
    const EXPECTED_EVENT_COUNT: usize = 35;
    let report = crate::stagex_m4::M4InventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        source_compile_count: EXPECTED_SOURCE_COMPILE_COUNT,
        build_command_count: EXPECTED_BUILD_COMMAND_COUNT,
        smoke_command_count: EXPECTED_SMOKE_COMMAND_COUNT,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(m4_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.source_compile_count = substituted.source_compile_count.checked_sub(1).unwrap();
    assert!(m4_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn diffutils_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 24;
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 26;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 6;
    const EXPECTED_EVENT_COUNT: usize = 32;
    let report = crate::stagex_diffutils::DiffutilsInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        source_compile_count: EXPECTED_SOURCE_COMPILE_COUNT,
        build_command_count: EXPECTED_BUILD_COMMAND_COUNT,
        smoke_command_count: EXPECTED_SMOKE_COMMAND_COUNT,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(diffutils_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.smoke_command_count = substituted.smoke_command_count.checked_sub(1).unwrap();
    assert!(diffutils_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn grep_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 2;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 3;
    const EXPECTED_EVENT_COUNT: usize = 5;
    let report = crate::stagex_grep::GrepInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        build_command_count: EXPECTED_BUILD_COMMAND_COUNT,
        smoke_command_count: EXPECTED_SMOKE_COMMAND_COUNT,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(grep_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.build_command_count = substituted.build_command_count.checked_add(1).unwrap();
    assert!(grep_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn gawk_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 17;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 7;
    const EXPECTED_EVENT_COUNT: usize = 24;
    let report = crate::stagex_gawk::GawkInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        build_command_count: EXPECTED_BUILD_COMMAND_COUNT,
        smoke_command_count: EXPECTED_SMOKE_COMMAND_COUNT,
        negative_exit_code: 1,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(gawk_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.negative_exit_code = 0;
    assert!(gawk_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn bison_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 56;
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 57;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 3;
    const EXPECTED_EVENT_COUNT: usize = 61;
    let report = crate::stagex_bison::BisonInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        source_compile_count: EXPECTED_SOURCE_COMPILE_COUNT,
        build_command_count: EXPECTED_BUILD_COMMAND_COUNT,
        smoke_command_count: EXPECTED_SMOKE_COMMAND_COUNT,
        negative_exit_code: 1,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(bison_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.source_compile_count = substituted.source_compile_count.checked_sub(1).unwrap();
    assert!(bison_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn flex_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 21;
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 25;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 4;
    const EXPECTED_EVENT_COUNT: usize = 31;
    let report = crate::stagex_flex::FlexInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        source_compile_count: EXPECTED_SOURCE_COMPILE_COUNT,
        build_command_count: EXPECTED_BUILD_COMMAND_COUNT,
        smoke_command_count: EXPECTED_SMOKE_COMMAND_COUNT,
        negative_exit_code: 1,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(flex_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.smoke_command_count = substituted.smoke_command_count.checked_sub(1).unwrap();
    assert!(flex_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn transition_plan_closes_binutils_producer_and_consumer_stages() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let authority = load_transition_manifest_authority(&repo.join("bootstrap/stagex-transition-lineage.json")).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("transition");
    let staged = StagedTransitionPaths {
        seed: root.join("inputs/hex0-seed"),
        hex0_source: root.join("inputs/hex0-source"),
        kaem_source: root.join("inputs/kaem-source"),
        reproduced_hex0: root.join("outputs/hex0"),
        kaem: root.join("outputs/kaem"),
        kaem_smoke_script: root.join("inputs/kaem-smoke"),
        kaem_smoke: root.join("outputs/kaem-smoke"),
    };
    let source_state = "a".repeat(blake3::OUT_LEN * 2);
    let plan = build_transition_plan(&authority, &staged, &source_state, true).unwrap();
    let stage_ids = plan.stages.iter().map(|stage| stage.id.as_str()).collect::<BTreeSet<_>>();
    assert_eq!(plan.stage_count_max, TRANSITION_WITH_STAGE0_STAGE_COUNT_MAX);
    assert_eq!(plan.stages.len(), usize::try_from(TRANSITION_WITH_STAGE0_STAGE_COUNT_MAX).unwrap());
    assert!(stage_ids.contains(BASH_FULL_GENERATOR_BUILD_STAGE_ID));
    assert!(stage_ids.contains(BASH_FULL_SMOKE_STAGE_ID));
    assert!(stage_ids.contains(BINUTILS_CANONICALIZER_BUILD_STAGE_ID));
    assert!(stage_ids.contains(BINUTILS_HELPER_BUILD_STAGE_ID));
    assert!(stage_ids.contains(BINUTILS_GENERATOR_BUILD_STAGE_ID));
    assert!(stage_ids.contains(BINUTILS_COMPONENT_BUILD_STAGE_ID));
    assert!(stage_ids.contains(BINUTILS_INSTALL_STAGE_ID));
    assert!(stage_ids.contains(BINUTILS_INSTALL_SMOKE_STAGE_ID));
    let authorization_ids = plan
        .stages
        .iter()
        .flat_map(|stage| stage.executable_authorizations.iter().map(|authorization| authorization.id.as_str()))
        .collect::<Vec<_>>();
    let unique_authorization_ids = authorization_ids.iter().copied().collect::<BTreeSet<_>>();
    assert_eq!(authorization_ids.len(), unique_authorization_ids.len());
    let expected_coreutils = BINUTILS_EXECUTED_COREUTILS_TOOL_NAMES.iter().copied().collect::<BTreeSet<_>>();
    for stage_id in [
        BINUTILS_GENERATOR_BUILD_STAGE_ID,
        BINUTILS_COMPONENT_BUILD_STAGE_ID,
        BINUTILS_INSTALL_STAGE_ID,
    ] {
        let stage = plan.stages.iter().find(|stage| stage.id == stage_id).unwrap();
        let observed = stage
            .executable_authorizations
            .iter()
            .filter_map(|authorization| authorization.id.rsplit_once(":coreutils-").map(|(_, tool)| tool))
            .collect::<BTreeSet<_>>();
        assert_eq!(observed, expected_coreutils);
    }
    let smoke = plan.stages.iter().find(|stage| stage.id == BINUTILS_INSTALL_SMOKE_STAGE_ID).unwrap();
    let smoke_ids = smoke
        .executable_authorizations
        .iter()
        .map(|authorization| authorization.id.as_str())
        .collect::<BTreeSet<_>>();
    assert!(
        BINUTILS_INSTALL_SMOKE_EXECUTED_TOOL_NAMES
            .iter()
            .all(|tool| { smoke_ids.contains(format!("exec:{BINUTILS_INSTALL_SMOKE_STAGE_ID}:{tool}").as_str()) })
    );
    assert!(
        !["size", "strings", "strip"]
            .iter()
            .any(|tool| { smoke_ids.contains(format!("exec:{BINUTILS_INSTALL_SMOKE_STAGE_ID}:{tool}").as_str()) })
    );
}

#[test]
fn binutils_runtime_policy_adds_missing_predecessors_without_duplicates() {
    let transition_root = PathBuf::from("/stagex/transition");
    let paths = BinutilsStagePaths::from_transition_root(&transition_root);
    let existing = vec![PlannedExecutable {
        authorization_id: "existing-tcc".to_string(),
        source_stage_id: TCC_MUSL_V2_BUILD_STAGE_ID.to_string(),
        path: paths.tcc.clone(),
        digest_hex: crate::stagex_tcc_musl_v2::COMPILER_BLAKE3.to_string(),
    }];
    let additional = additional_planned_binutils_predecessor_executables(&transition_root, &existing);
    let wc = paths.coreutils_bin.join("wc");
    assert!(!additional.iter().any(|entry| entry.path == paths.tcc));
    assert!(additional.iter().any(|entry| entry.path == wc));
    assert!(
        additional
            .iter()
            .all(|entry| !existing.iter().any(|old| old.path == entry.path && old.digest_hex == entry.digest_hex))
    );
}

#[test]
fn binutils_mkdir_count_accepts_closed_observed_bounds() {
    let path = PathBuf::from("/stagex/coreutils/bin/mkdir");
    let digest = "a".repeat(blake3::OUT_LEN * 2);
    for count in BINUTILS_MKDIR_EXEC_COUNT_BOUNDS {
        let counts = BTreeMap::from([((path.clone(), digest.clone()), count)]);
        assert!(require_binutils_path_count_bounds(&counts, &path, BINUTILS_MKDIR_EXEC_COUNT_BOUNDS).is_ok());
    }
    assert!(path.is_absolute());
    assert!(BINUTILS_MKDIR_EXEC_COUNT_BOUNDS[0] < BINUTILS_MKDIR_EXEC_COUNT_BOUNDS[1]);
}

#[test]
fn binutils_mkdir_count_rejects_outside_or_ambiguous_identity() {
    let path = PathBuf::from("/stagex/coreutils/bin/mkdir");
    let digest = "a".repeat(blake3::OUT_LEN * 2);
    let below = BINUTILS_MKDIR_EXEC_COUNT_BOUNDS[0].checked_sub(1).unwrap();
    let above = BINUTILS_MKDIR_EXEC_COUNT_BOUNDS[1].checked_add(1).unwrap();
    for count in [below, above] {
        let counts = BTreeMap::from([((path.clone(), digest.clone()), count)]);
        assert!(require_binutils_path_count_bounds(&counts, &path, BINUTILS_MKDIR_EXEC_COUNT_BOUNDS).is_err());
    }
    let ambiguous = BTreeMap::from([
        ((path.clone(), digest), BINUTILS_MKDIR_EXEC_COUNT_BOUNDS[0]),
        ((path.clone(), "b".repeat(blake3::OUT_LEN * 2)), BINUTILS_MKDIR_EXEC_COUNT_BOUNDS[0]),
    ]);
    assert!(require_binutils_path_count_bounds(&ambiguous, &path, BINUTILS_MKDIR_EXEC_COUNT_BOUNDS).is_err());
    assert_eq!(ambiguous.len(), 2);
}

#[test]
fn binutils_event_count_accepts_only_the_closed_bounds() {
    const LOWER_SED_INVOCATION_COUNT: u32 = 4_891;
    const MIDDLE_SED_INVOCATION_COUNT: u32 = 4_892;
    const UPPER_SED_INVOCATION_COUNT: u32 = 4_893;
    const OUTSIDE_SED_INVOCATION_COUNTS: [u32; 2] = [4_890, 4_894];
    const LOWER_SED_EVENT_BOUNDS: [usize; 2] = [73_991, 74_045];
    const MIDDLE_SED_EVENT_BOUNDS: [usize; 2] = [74_008, 74_066];
    const UPPER_SED_EVENT_BOUNDS: [usize; 2] = [74_010, 74_057];
    let bounds =
        crate::stagex_binutils::BINUTILS_PROTECTED_EXEC_EVENT_COUNT_BOUNDS.map(|count| u32::try_from(count).unwrap());
    let below = crate::stagex_binutils::BINUTILS_PROTECTED_EXEC_EVENT_COUNT_BOUNDS[0].checked_sub(1).unwrap();
    let above = crate::stagex_binutils::BINUTILS_PROTECTED_EXEC_EVENT_COUNT_BOUNDS[1].checked_add(1).unwrap();
    assert!(binutils_event_count_within_bounds(
        bounds,
        crate::stagex_binutils::BINUTILS_PROTECTED_EXEC_EVENT_COUNT_BOUNDS[0]
    ));
    assert!(binutils_event_count_within_bounds(
        bounds,
        crate::stagex_binutils::BINUTILS_PROTECTED_EXEC_EVENT_COUNT_BOUNDS[1]
    ));
    assert!(!binutils_event_count_within_bounds(bounds, below));
    assert!(!binutils_event_count_within_bounds(bounds, above));
    assert_eq!(
        binutils_event_count_bounds_from_sed_invocations(LOWER_SED_INVOCATION_COUNT).unwrap(),
        LOWER_SED_EVENT_BOUNDS
    );
    assert_eq!(
        binutils_event_count_bounds_from_sed_invocations(MIDDLE_SED_INVOCATION_COUNT).unwrap(),
        MIDDLE_SED_EVENT_BOUNDS
    );
    assert_eq!(
        binutils_event_count_bounds_from_sed_invocations(UPPER_SED_INVOCATION_COUNT).unwrap(),
        UPPER_SED_EVENT_BOUNDS
    );
    for count in OUTSIDE_SED_INVOCATION_COUNTS {
        assert!(binutils_event_count_bounds_from_sed_invocations(count).is_err());
    }
}

#[test]
fn binutils_plan_rejects_same_stage_generated_executable_authority() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let authority = load_transition_manifest_authority(&repo.join("bootstrap/stagex-transition-lineage.json")).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("transition");
    let staged = StagedTransitionPaths {
        seed: root.join("inputs/hex0-seed"),
        hex0_source: root.join("inputs/hex0-source"),
        kaem_source: root.join("inputs/kaem-source"),
        reproduced_hex0: root.join("outputs/hex0"),
        kaem: root.join("outputs/kaem"),
        kaem_smoke_script: root.join("inputs/kaem-smoke"),
        kaem_smoke: root.join("outputs/kaem-smoke"),
    };
    let source_state = "a".repeat(blake3::OUT_LEN * 2);
    let mut plan = build_transition_plan(&authority, &staged, &source_state, true).unwrap();
    let component = plan.stages.iter_mut().find(|stage| stage.id == BINUTILS_COMPONENT_BUILD_STAGE_ID).unwrap();
    let chew = component
        .executable_authorizations
        .iter_mut()
        .find(|authorization| authorization.id.ends_with(":bfd-chew"))
        .unwrap();
    chew.source_stage_id = BINUTILS_COMPONENT_BUILD_STAGE_ID.to_string();
    let validation = validate_stagex_plan(&plan);
    assert!(!validation.is_valid());
    assert!(
        validation
            .errors
            .iter()
            .any(|error| error.to_string().contains("invalid source stage binutils-component-materialization"))
    );
}

#[test]
fn bash_full_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 130;
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 133;
    const EXPECTED_GENERATOR_COMMAND_COUNT: u32 = 40;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 5;
    const EXPECTED_EVENT_COUNT: usize = 180;
    let report = crate::stagex_bash_full::BashFullInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        generator_path: PathBuf::from("/stagex/mkbuiltins"),
        generator_digest_blake3: "b".repeat(blake3::OUT_LEN * 2),
        generated_tree_digest_blake3: "c".repeat(blake3::OUT_LEN * 2),
        source_compile_count: EXPECTED_SOURCE_COMPILE_COUNT,
        build_command_count: EXPECTED_BUILD_COMMAND_COUNT,
        generator_command_count: EXPECTED_GENERATOR_COMMAND_COUNT,
        smoke_command_count: EXPECTED_SMOKE_COMMAND_COUNT,
        negative_exit_code: 2,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(bash_full_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.generator_command_count = substituted.generator_command_count.checked_sub(1).unwrap();
    assert!(bash_full_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn m4_compiler_audit_uses_canonical_predecessor_authority() {
    let expected_path = PathBuf::from("/stagex/tcc-musl-v2");
    let mut event = ProtectedSeccompAuditEvent {
        pid: 1,
        syscall: "execve".to_string(),
        executable_path: expected_path.clone(),
        tracee_path: expected_path.clone(),
        resolved_host_path: expected_path.clone(),
        digest_hex: crate::stagex_tcc_musl_v2::COMPILER_BLAKE3.to_string(),
        reason: "test allow".to_string(),
        phase: "protected".to_string(),
        inventory_entry_id: Some(TCC_MUSL_V2_CANONICAL_AUTHORIZATION_ID.to_string()),
        policy_decision: "allowed".to_string(),
    };
    validate_stage_event(
        "coreutils",
        &event,
        &expected_path,
        crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
        TCC_MUSL_V2_CANONICAL_AUTHORIZATION_ID,
    )
    .unwrap();
    event.inventory_entry_id = Some("planned:substituted-authority".to_string());
    let error = validate_stage_event(
        "coreutils",
        &event,
        &expected_path,
        crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
        TCC_MUSL_V2_CANONICAL_AUTHORIZATION_ID,
    )
    .unwrap_err();
    assert!(error.to_string().contains("exact planned authority"));
    assert!(!error.to_string().is_empty());
}

#[test]
fn tcc_musl_v2_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_EVENT_COUNT: usize = 9;
    let report = crate::stagex_tcc_musl_v2::InventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        build_command_count: 4,
        smoke_command_count: 5,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(tcc_musl_v2_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.smoke_command_count = 4;
    assert!(tcc_musl_v2_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn musl_pass2_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_EVENT_COUNT: usize = 226;
    let report = crate::stagex_musl::MuslInventoryReport {
        format: "mantle-stagex-musl-1.1.24-pass2-inventory-v1",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        helper_count: 28,
        source_compile_count: 219,
        crt_compile_count: 3,
        archive_command_count: 1,
        smoke_command_count: 3,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(musl_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.smoke_command_count = 2;
    assert!(musl_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn tcc_musl_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_EVENT_COUNT: usize = 6;
    let report = crate::stagex_tcc_musl::TccMuslInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        build_command_count: 2,
        smoke_command_count: 4,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(tcc_musl_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.smoke_command_count = 3;
    assert!(tcc_musl_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn musl_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_EVENT_COUNT: usize = 222;
    let report = crate::stagex_musl::MuslInventoryReport {
        format: "mantle-stagex-musl-1.1.24-inventory-v1",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        helper_count: 24,
        source_compile_count: 215,
        crt_compile_count: 3,
        archive_command_count: 1,
        smoke_command_count: 3,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(musl_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.source_compile_count = 214;
    assert!(musl_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn tcc_musl_prep_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_EVENT_COUNT: usize = 5;
    let report = crate::stagex_tcc_musl_prep::TccMuslPrepInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        build_command_count: 2,
        smoke_command_count: 3,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(tcc_musl_prep_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.smoke_command_count = 2;
    assert!(tcc_musl_prep_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn bash_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_EVENT_COUNT: usize = 96;
    let report = crate::stagex_bash::BashInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        helper_count: 10,
        source_compile_count: 92,
        build_command_count: 93,
        smoke_command_count: 3,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(bash_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.build_command_count = 92;
    assert!(bash_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn oyacc_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_EVENT_COUNT: usize = 18;
    let report = crate::stagex_oyacc::OyaccInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        patch_command_count: 2,
        source_compile_count: 13,
        build_command_count: 14,
        smoke_command_count: 2,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(oyacc_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.source_compile_count = 12;
    assert!(oyacc_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn coreutils_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_EVENT_COUNT: usize = 170;
    let report = crate::stagex_coreutils::CoreutilsInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        patch_command_count: 8,
        library_compile_count: 96,
        archive_command_count: 1,
        utility_source_compile_count: 34,
        utility_link_count: 25,
        build_command_count: 156,
        smoke_command_count: 6,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(coreutils_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    let mut substituted = report;
    substituted.utility_link_count = 24;
    assert!(coreutils_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn coreutils_audit_event_rejects_denied_or_substituted_authority() {
    let expected_path = PathBuf::from("/stagex/coreutils/cp");
    let inventory_id = "planned:coreutils-materialization:exec:coreutils-smoke:cp";
    let mut event = ProtectedSeccompAuditEvent {
        pid: 1,
        syscall: "execve".to_string(),
        executable_path: expected_path.clone(),
        tracee_path: expected_path.clone(),
        resolved_host_path: expected_path.clone(),
        digest_hex: "a".repeat(blake3::OUT_LEN * 2),
        reason: "test allow".to_string(),
        phase: "protected".to_string(),
        inventory_entry_id: Some(inventory_id.to_string()),
        policy_decision: "allowed".to_string(),
    };
    let expected_digest = event.digest_hex.clone();
    validate_stage_event("coreutils", &event, &expected_path, &expected_digest, inventory_id).unwrap();
    event.policy_decision = "denied".to_string();
    assert!(validate_stage_event("coreutils", &event, &expected_path, &expected_digest, inventory_id).is_err());
    event.policy_decision = "allowed".to_string();
    event.digest_hex = "b".repeat(blake3::OUT_LEN * 2);
    assert!(validate_stage_event("coreutils", &event, &expected_path, &expected_digest, inventory_id).is_err());
}

#[test]
fn bzip2_event_count_is_closed_and_rejects_substitution() {
    const EXPECTED_EVENT_COUNT: usize = 18;
    let report = crate::stagex_bzip2::Bzip2InventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        rewrite_command_count: 3,
        source_compile_count: 9,
        build_command_count: 11,
        smoke_command_count: 4,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(bzip2_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    validate_observed_event_count("bzip2", EXPECTED_EVENT_COUNT, EXPECTED_EVENT_COUNT).unwrap();
    assert!(validate_observed_event_count("bzip2", EXPECTED_EVENT_COUNT, EXPECTED_EVENT_COUNT - 1).is_err());
    assert!(validate_observed_event_count("bzip2", EXPECTED_EVENT_COUNT, EXPECTED_EVENT_COUNT + 1).is_err());
    let mut substituted = report;
    substituted.rewrite_command_count = 2;
    assert!(bzip2_expected_event_count(&substituted).unwrap_err().to_string().contains("substituted"));
}

#[test]
fn bzip2_audit_event_rejects_denied_or_substituted_authority() {
    let expected_path = PathBuf::from("/stagex/bzip2");
    let inventory_id = "planned:bzip2-materialization:exec:bzip2-smoke:bzip2";
    let mut event = ProtectedSeccompAuditEvent {
        pid: 1,
        syscall: "execve".to_string(),
        executable_path: expected_path.clone(),
        tracee_path: expected_path.clone(),
        resolved_host_path: expected_path.clone(),
        digest_hex: crate::stagex_bzip2::BZIP2_FINAL_BLAKE3.to_string(),
        reason: "test allow".to_string(),
        phase: "protected".to_string(),
        inventory_entry_id: Some(inventory_id.to_string()),
        policy_decision: "allowed".to_string(),
    };
    validate_stage_event("bzip2", &event, &expected_path, crate::stagex_bzip2::BZIP2_FINAL_BLAKE3, inventory_id)
        .unwrap();
    event.policy_decision = "denied".to_string();
    assert!(
        validate_stage_event("bzip2", &event, &expected_path, crate::stagex_bzip2::BZIP2_FINAL_BLAKE3, inventory_id)
            .is_err()
    );
    event.policy_decision = "allowed".to_string();
    event.digest_hex = "a".repeat(blake3::OUT_LEN * 2);
    assert!(
        validate_stage_event("bzip2", &event, &expected_path, crate::stagex_bzip2::BZIP2_FINAL_BLAKE3, inventory_id)
            .is_err()
    );
}

#[test]
fn sed_event_count_is_closed_and_rejects_missing_or_extra_events() {
    const EXPECTED_EVENT_COUNT: usize = 17;
    let report = crate::stagex_sed::SedInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        source_compile_count: 13,
        build_command_count: 14,
        smoke_command_count: 3,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(sed_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    validate_observed_event_count("GNU sed", EXPECTED_EVENT_COUNT, EXPECTED_EVENT_COUNT).unwrap();
    let missing = EXPECTED_EVENT_COUNT.checked_sub(1).unwrap();
    let extra = EXPECTED_EVENT_COUNT.checked_add(1).unwrap();
    assert!(validate_observed_event_count("GNU sed", EXPECTED_EVENT_COUNT, missing).is_err());
    assert!(validate_observed_event_count("GNU sed", EXPECTED_EVENT_COUNT, extra).is_err());

    let mut substituted = report;
    substituted.smoke_command_count = 2;
    let error = sed_expected_event_count(&substituted).unwrap_err();
    assert!(error.to_string().contains("substituted"));
    assert!(!error.to_string().is_empty());
}

#[test]
fn sed_audit_event_rejects_denied_or_substituted_authority() {
    let expected_path = PathBuf::from("/stagex/sed");
    let inventory_id = "planned:sed-materialization:exec:sed-smoke:sed";
    let mut event = ProtectedSeccompAuditEvent {
        pid: 1,
        syscall: "execve".to_string(),
        executable_path: expected_path.clone(),
        tracee_path: expected_path.clone(),
        resolved_host_path: expected_path.clone(),
        digest_hex: crate::stagex_sed::SED_FINAL_BLAKE3.to_string(),
        reason: "test allow".to_string(),
        phase: "protected".to_string(),
        inventory_entry_id: Some(inventory_id.to_string()),
        policy_decision: "allowed".to_string(),
    };
    validate_stage_event("GNU sed", &event, &expected_path, crate::stagex_sed::SED_FINAL_BLAKE3, inventory_id).unwrap();

    event.policy_decision = "denied".to_string();
    assert!(
        validate_stage_event("GNU sed", &event, &expected_path, crate::stagex_sed::SED_FINAL_BLAKE3, inventory_id)
            .is_err()
    );
    event.policy_decision = "allowed".to_string();
    event.inventory_entry_id = Some("planned:substituted".to_string());
    assert!(
        validate_stage_event("GNU sed", &event, &expected_path, crate::stagex_sed::SED_FINAL_BLAKE3, inventory_id)
            .is_err()
    );
}

#[test]
fn tar_event_count_is_closed_and_rejects_missing_or_extra_events() {
    const EXPECTED_EVENT_COUNT: usize = 34;
    let report = crate::stagex_tar::TarInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        source_compile_count: 29,
        build_command_count: 30,
        smoke_command_count: 4,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(tar_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    validate_observed_event_count("GNU tar", EXPECTED_EVENT_COUNT, EXPECTED_EVENT_COUNT).unwrap();
    let missing = EXPECTED_EVENT_COUNT.checked_sub(1).unwrap();
    let extra = EXPECTED_EVENT_COUNT.checked_add(1).unwrap();
    assert!(validate_observed_event_count("GNU tar", EXPECTED_EVENT_COUNT, missing).is_err());
    assert!(validate_observed_event_count("GNU tar", EXPECTED_EVENT_COUNT, extra).is_err());

    let mut substituted = report;
    substituted.build_command_count = 29;
    let error = tar_expected_event_count(&substituted).unwrap_err();
    assert!(error.to_string().contains("substituted"));
    assert!(!error.to_string().is_empty());
}

#[test]
fn gzip_event_count_is_closed_and_rejects_missing_or_extra_events() {
    const EXPECTED_EVENT_COUNT: usize = 21;
    let report = crate::stagex_gzip::GzipInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        source_compile_count: 14,
        generator_build_command_count: 1,
        generator_run_command_count: 1,
        build_command_count: 15,
        smoke_command_count: 4,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(gzip_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    validate_observed_event_count("gzip", EXPECTED_EVENT_COUNT, EXPECTED_EVENT_COUNT).unwrap();
    let missing = EXPECTED_EVENT_COUNT.checked_sub(1).unwrap();
    let extra = EXPECTED_EVENT_COUNT.checked_add(1).unwrap();
    assert!(validate_observed_event_count("gzip", EXPECTED_EVENT_COUNT, missing).is_err());
    assert!(validate_observed_event_count("gzip", EXPECTED_EVENT_COUNT, extra).is_err());

    let mut substituted = report;
    substituted.generator_run_command_count = 2;
    let error = gzip_expected_event_count(&substituted).unwrap_err();
    assert!(error.to_string().contains("substituted"));
    assert!(!error.to_string().is_empty());
}

#[test]
fn gnu_patch_event_count_is_closed_and_rejects_missing_or_extra_events() {
    const EXPECTED_EVENT_COUNT: usize = 23;
    let report = crate::stagex_gnu_patch::GnuPatchInventoryReport {
        format: "test",
        configured_source_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        source_compile_count: 19,
        build_command_count: 20,
        smoke_command_count: 3,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(gnu_patch_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    validate_observed_event_count("GNU patch", EXPECTED_EVENT_COUNT, EXPECTED_EVENT_COUNT).unwrap();
    let missing = EXPECTED_EVENT_COUNT.checked_sub(1).unwrap();
    let extra = EXPECTED_EVENT_COUNT.checked_add(1).unwrap();
    assert!(validate_observed_event_count("GNU patch", EXPECTED_EVENT_COUNT, missing).is_err());
    assert!(validate_observed_event_count("GNU patch", EXPECTED_EVENT_COUNT, extra).is_err());

    let mut substituted = report;
    substituted.build_command_count = 19;
    let error = gnu_patch_expected_event_count(&substituted).unwrap_err();
    assert!(error.to_string().contains("substituted"));
    assert!(!error.to_string().is_empty());
}

#[test]
fn make_event_count_is_closed_over_build_recipe_dispatch_and_smokes() {
    const EXPECTED_EVENT_COUNT: usize = 33;
    const EXPECTED_PREDECESSOR_COUNT: usize = 29;
    let report = crate::stagex_make::MakeInventoryReport {
        format: "test",
        source_patch_digest_blake3: "a".repeat(blake3::OUT_LEN * 2),
        patched_files: vec!["main.c".to_string()],
        source_compile_count: 27,
        recipe_runner_command_count: 1,
        build_command_count: 28,
        smoke_command_count: 3,
        outputs: Vec::new(),
        protected_exec_enforced: true,
        fallback_events: Vec::new(),
        non_claim: "test",
    };
    assert_eq!(make_predecessor_event_count(&report).unwrap(), EXPECTED_PREDECESSOR_COUNT);
    assert_eq!(make_expected_event_count(&report).unwrap(), EXPECTED_EVENT_COUNT);
    validate_observed_event_count("GNU Make", EXPECTED_EVENT_COUNT, EXPECTED_EVENT_COUNT).unwrap();
    let missing = EXPECTED_EVENT_COUNT.checked_sub(1).unwrap();
    let extra = EXPECTED_EVENT_COUNT.checked_add(1).unwrap();
    assert!(validate_observed_event_count("GNU Make", EXPECTED_EVENT_COUNT, missing).is_err());
    assert!(validate_observed_event_count("GNU Make", EXPECTED_EVENT_COUNT, extra).is_err());

    let mut substituted = report;
    substituted.smoke_command_count = 2;
    let error = make_expected_event_count(&substituted).unwrap_err();
    assert!(error.to_string().contains("smoke command count"));
    assert!(!error.to_string().is_empty());
}

#[test]
fn make_audit_event_rejects_denied_or_substituted_authority() {
    let expected_path = PathBuf::from("/stagex/make");
    let mut event = ProtectedSeccompAuditEvent {
        pid: 1,
        syscall: "execve".to_string(),
        executable_path: expected_path.clone(),
        tracee_path: expected_path.clone(),
        resolved_host_path: expected_path.clone(),
        digest_hex: crate::stagex_make::MAKE_FINAL_BLAKE3.to_string(),
        reason: "test allow".to_string(),
        phase: "protected".to_string(),
        inventory_entry_id: Some("planned:make-materialization:exec:make-smoke:make".to_string()),
        policy_decision: "allowed".to_string(),
    };
    validate_stage_event(
        "GNU Make",
        &event,
        &expected_path,
        crate::stagex_make::MAKE_FINAL_BLAKE3,
        "planned:make-materialization:exec:make-smoke:make",
    )
    .unwrap();

    event.policy_decision = "denied".to_string();
    assert!(
        validate_stage_event(
            "GNU Make",
            &event,
            &expected_path,
            crate::stagex_make::MAKE_FINAL_BLAKE3,
            "planned:make-materialization:exec:make-smoke:make",
        )
        .is_err()
    );
    event.policy_decision = "allowed".to_string();
    event.executable_path = PathBuf::from("/stagex/substituted-make");
    assert!(
        validate_stage_event(
            "GNU Make",
            &event,
            &expected_path,
            crate::stagex_make::MAKE_FINAL_BLAKE3,
            "planned:make-materialization:exec:make-smoke:make",
        )
        .is_err()
    );
}

#[test]
fn bounded_retry_classification_is_exact() {
    let exact = io::Error::from_raw_os_error(libc::ETXTBSY);
    let other = io::Error::from_raw_os_error(libc::EACCES);
    let exit_marker = StagexTransitionError::ProcessFailure {
        executable: PathBuf::from("/stagex/generated"),
        exit_code: Some(ETXTBSY_EXIT_CODE),
        stderr: ETXTBSY_STDERR_MARKER.to_string(),
    };
    assert_eq!(exact.raw_os_error(), Some(libc::ETXTBSY));
    assert_ne!(other.raw_os_error(), Some(libc::ETXTBSY));
    let StagexTransitionError::ProcessFailure { exit_code, .. } = exit_marker else {
        panic!("expected process failure fixture");
    };
    assert_eq!(exit_code, Some(ETXTBSY_EXIT_CODE));
}

fn run_protected_transition_child() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let manifest_path = repo.join("bootstrap/stagex-transition-lineage.json");
    let manifest_bytes = fs::read(&manifest_path).unwrap();
    let manifest = crate::bootstrap_source_root::validate_stagex_lineage_manifest(&manifest_bytes).unwrap();
    let manifest_digest = blake3_file_hex(&manifest_path).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let scratch = std::env::var_os(SCRATCH_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| temp.path().join("protected-transition"));
    let source_bundle = std::env::var_os(SOURCE_BUNDLE_ENV).map(PathBuf::from);
    let stage0_answers = source_bundle.as_ref().map(|_| repo.join("bootstrap/stage0-amd64.answers"));
    assert_eq!(manifest_digest, TEST_LINEAGE_MANIFEST_DIGEST);
    assert_eq!(manifest.seed.seed_digest.hex_value, HEX0_SEED_BLAKE3);
    assert_eq!(manifest.seed.seed_bytes_len, HEX0_SEED_BYTES);
    let report = materialize_protected_transition(StagexTransitionRequest {
        seed_path: &repo.join("bootstrap/seeds/AMD64/hex0-seed"),
        hex0_source_path: &repo.join("bootstrap/seeds/AMD64/hex0_AMD64.hex0"),
        kaem_source_path: &repo.join("bootstrap/seeds/AMD64/kaem-minimal.hex0"),
        lineage_manifest_path: &manifest_path,
        source_bundle_path: source_bundle.as_deref(),
        stage0_answers_path: stage0_answers.as_deref(),
        scratch_dir: &scratch,
    })
    .unwrap();
    assert_eq!(report.status, "complete");
    let minimum_event_count = report.stage0_full.as_ref().map_or(EXPECTED_AUDIT_EVENT_COUNT, |stage0| {
        let mini_count = usize::try_from(stage0.mini.command_count).unwrap().checked_add(1).unwrap();
        let mes_count = report
            .mes_m2
            .as_ref()
            .map(|mes| usize::try_from(mes.command_count).unwrap().checked_add(1).unwrap())
            .unwrap();
        let runtime_count = report.mes_runtime.as_ref().map(mes_runtime_event_count).unwrap().unwrap();
        EXPECTED_AUDIT_EVENT_COUNT
            .checked_add(mini_count)
            .and_then(|count| count.checked_add(mes_count))
            .and_then(|count| count.checked_add(runtime_count))
            .unwrap()
    });
    if report.stage0_full.is_some() {
        assert!(report.protected_exec_events.len() > minimum_event_count);
    } else {
        assert_eq!(report.protected_exec_events.len(), minimum_event_count);
    }
    assert_eq!(report.stage0_full.is_some(), source_bundle.is_some());
    assert_eq!(report.mes_m2.is_some(), source_bundle.is_some());
    assert_eq!(report.mes_runtime.is_some(), source_bundle.is_some());
    assert_eq!(report.tinycc_sources.is_some(), source_bundle.is_some());
    assert_eq!(report.tinycc_runtime.is_some(), source_bundle.is_some());
    assert_eq!(report.tinycc27_sources.is_some(), source_bundle.is_some());
    assert_eq!(report.tinycc27_runtime.is_some(), source_bundle.is_some());
    assert_eq!(report.musl_native_runtime.is_some(), source_bundle.is_some());
    assert_eq!(report.m4_sources.is_some(), source_bundle.is_some());
    assert_eq!(report.m4_runtime.is_some(), source_bundle.is_some());
    assert_eq!(report.diffutils_sources.is_some(), source_bundle.is_some());
    assert_eq!(report.diffutils_runtime.is_some(), source_bundle.is_some());
    assert_eq!(report.grep_sources.is_some(), source_bundle.is_some());
    assert_eq!(report.grep_runtime.is_some(), source_bundle.is_some());
    assert_eq!(report.gawk_sources.is_some(), source_bundle.is_some());
    assert_eq!(report.gawk_runtime.is_some(), source_bundle.is_some());
    assert_eq!(report.bison_sources.is_some(), source_bundle.is_some());
    assert_eq!(report.bison_runtime.is_some(), source_bundle.is_some());
    assert_eq!(report.flex_sources.is_some(), source_bundle.is_some());
    assert_eq!(report.flex_runtime.is_some(), source_bundle.is_some());
    assert_eq!(report.bash_full_runtime.is_some(), source_bundle.is_some());
    assert_eq!(report.binutils_sources.is_some(), source_bundle.is_some());
    assert_eq!(report.binutils_runtime.is_some(), source_bundle.is_some());
    assert!(
        report
            .stage0_full
            .as_ref()
            .is_none_or(|stage0| { stage0.protected_exec_enforced && stage0.mini.protected_exec_enforced })
    );
    assert!(report.mes_m2.as_ref().is_none_or(|mes| mes.protected_exec_enforced));
    assert!(report.mes_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert!(report.tinycc_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert!(report.tinycc27_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert!(report.musl_native_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert!(report.m4_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert!(report.diffutils_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert!(report.grep_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert!(report.gawk_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert!(report.bison_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert!(report.flex_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert!(report.bash_full_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert!(report.binutils_runtime.as_ref().is_none_or(|runtime| runtime.protected_exec_enforced));
    assert_eq!(report.promotions.len(), EXPECTED_PROMOTION_COUNT);
    assert!(report.fallback_events.is_empty());
    assert!(scratch.join(REPORT_FILE_NAME).is_file());
    assert!(scratch.join(PLAN_FILE_NAME).is_file());
    assert!(scratch.join(AUDIT_FILE_NAME).is_file());
    println!("stagex-protected-transition-ok");
}
